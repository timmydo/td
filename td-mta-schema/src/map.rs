//! Every table of td-mta's PostgreSQL schema [`SOURCE_VERSION`], and
//! what it becomes in [`SCHEMA`]: kept as a table, merged into another
//! table's column, collapsed, transient or dropped. It also names the
//! td-db tables no PostgreSQL table fills, which the converter derives
//! ([`DERIVED`]). The converter reads a PostgreSQL store through this
//! mapping; the tests hold it to both schemas.
//!
//! Table names are PostgreSQL's, schema-qualified. Columns keep their
//! PostgreSQL names unless an entry says otherwise. A converted table's check
//! or foreign key is either in [`SCHEMA`] (as a declared type or bound,
//! a `check`, a key, an index or a `foreign key`) or listed in
//! [`UNCARRIED`] with what enforces it instead.
//!
//! [`SOURCE_VERSION`]: crate::SOURCE_VERSION
//! [`SCHEMA`]: crate::SCHEMA

/// An unsigned td-db integer type a PostgreSQL integer narrows to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Width {
    U8,
    U16,
    U32,
    U64,
}

/// How a PostgreSQL value becomes a td-db value. Each transform keeps
/// null as null.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    /// Unchanged: `bytea` to `bytes`, `text` to `text`, `boolean` to
    /// `bool`.
    Same,
    /// An 8-byte big-endian `bytea` to `u64`; byte order is numeric
    /// order, so comparisons keep their meaning.
    Seq,
    /// An integer to the unsigned type, refused out of its range.
    Int(Width),
    /// An integer 0 or 1 to `bool`.
    Bool,
    /// A `bigint` of Unix-epoch milliseconds to `time`.
    Time,
    /// A `timestamptz` to `time`: Unix-epoch milliseconds, rounded up,
    /// so a lease never ends earlier than it did.
    Timestamptz,
    /// A chunk table's rows for one parent row, ordinals contiguous
    /// from 0, concatenated in ordinal order into one blob; no rows
    /// make the empty blob.
    Chunks,
    /// A `bytea` or `text` value to a blob of its bytes.
    ToBlob,
    /// As [`Transform::ToBlob`], an empty value to null.
    ToBlobOrNull,
    /// `source_account` and `source_object` to the SHA-256 of their
    /// [`source_ref_preimage`], as `bytes(32)`.
    SourceRef,
    /// A one-dimensional array's elements, each a row of `table`: the
    /// row's primary key columns of the same names, `ordinal` its
    /// 0-based position, and the element in this column.
    Elements {
        table: &'static str,
        ordinal: &'static str,
    },
}

/// A td-db column and the PostgreSQL columns it is made from.
#[derive(Clone, Copy, Debug)]
pub struct Column {
    pub tdb: &'static str,
    pub pg: &'static [&'static str],
    pub how: Transform,
}

/// A PostgreSQL column td-db does not hold, and why.
#[derive(Clone, Copy, Debug)]
pub struct Omitted {
    pub pg: &'static str,
    pub why: &'static str,
}

/// What one PostgreSQL table becomes.
#[derive(Clone, Copy, Debug)]
pub enum TableMap {
    /// A td-db table of its own, each column from `columns`.
    Kept {
        pg: &'static str,
        tdb: &'static str,
        columns: &'static [Column],
        omitted: &'static [Omitted],
    },
    /// Folded into one column of `into`: the rows matching a parent
    /// row by `key` (this table's column, the parent's), in `order`.
    Merged {
        pg: &'static str,
        into: &'static str,
        key: &'static [(&'static str, &'static str)],
        order: &'static str,
        column: Column,
    },
    /// Every row reduced to the one row of `into`, a singleton table
    /// whose `singleton` key is true: all rows must hold one value in
    /// each of `columns`, or the converter refuses the store. No rows
    /// is refused too, as td-mta refuses an empty ledger.
    Collapsed {
        pg: &'static str,
        into: &'static str,
        columns: &'static [Column],
        omitted: &'static [Omitted],
    },
    /// A source table whose rows have no meaning past the writer fence.
    /// Verify its catalog shape but read no rows during conversion.
    Transient {
        pg: &'static str,
        columns: &'static [(&'static str, &'static [&'static str])],
        why: &'static str,
    },
    /// Removed by a PostgreSQL migration. It must be absent.
    Dropped { pg: &'static str, why: &'static str },
}

impl TableMap {
    /// The PostgreSQL table, schema-qualified.
    pub const fn pg(&self) -> &'static str {
        match self {
            TableMap::Kept { pg, .. }
            | TableMap::Merged { pg, .. }
            | TableMap::Collapsed { pg, .. }
            | TableMap::Transient { pg, .. }
            | TableMap::Dropped { pg, .. } => pg,
        }
    }
}

/// Why td-db does not hold a PostgreSQL constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A regular expression: td-db has no pattern match. The length is
    /// carried; the alphabet is not.
    Pattern,
    /// `%`: td-db has no modulo. The bound is carried.
    Modulo,
    /// `/`: td-db has no division.
    Division,
    /// A bound on a value that is now a blob: a check cannot read a
    /// blob's length.
    BlobLength,
    /// A count of an array's elements, now child rows: a check reads
    /// its own row alone.
    ChildCount,
    /// A constraint on a column td-db does not hold ([`Omitted`]).
    OmittedColumn,
    /// A constraint on a chunk table's rows, now one blob column: the
    /// converter's [`Transform::Chunks`] checks it.
    Merged,
    /// Uniqueness of a value the key now holds only as its digest.
    Digest,
    /// A text value now a blob: td-db no longer checks it is UTF-8
    /// without NUL.
    Typing,
}

/// A converted table's check or foreign key td-db does not hold.
#[derive(Clone, Copy, Debug)]
pub struct Uncarried {
    /// The PostgreSQL table, schema-qualified.
    pub pg: &'static str,
    /// The constraint as its migration writes it.
    pub constraint: &'static str,
    pub why: Why,
    /// What enforces it instead.
    pub enforced_by: &'static str,
}

/// The bytes [`Transform::SourceRef`] hashes, into `out`: each of
/// `account` and `object` as a big-endian `u16` length and its bytes.
/// Its length, or `None` if a part is over `u16::MAX` bytes or `out`
/// is short.
pub fn source_ref_preimage(account: &[u8], object: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut at = 0usize;
    for part in [account, object] {
        let len = u16::try_from(part.len()).ok()?.to_be_bytes();
        let end = at.checked_add(2)?.checked_add(part.len())?;
        let dst = out.get_mut(at..end)?;
        let (head, tail) = dst.split_at_mut(2);
        head.copy_from_slice(&len);
        tail.copy_from_slice(part);
        at = end;
    }
    Some(at)
}

macro_rules! c {
    ($name:literal, $how:expr) => {
        Column {
            tdb: $name,
            pg: &[$name],
            how: $how,
        }
    };
}

use Transform::{Bool, Same, Seq, Time, ToBlob};
const U8: Transform = Transform::Int(Width::U8);
const U16: Transform = Transform::Int(Width::U16);
const U32: Transform = Transform::Int(Width::U32);
const U64: Transform = Transform::Int(Width::U64);

const CHUNK_COUNT: Omitted = Omitted {
    pg: "chunk_count",
    why: "the body's length over 64 KiB, rounded up; td-db chunks a blob itself",
};

/// A receipt keyed by account and operation, between two sequences.
macro_rules! receipt {
    ($pg:literal, $tdb:literal, [$($col:expr),* $(,)?]) => {
        TableMap::Kept {
            pg: $pg,
            tdb: $tdb,
            columns: &[
                c!("account", Same),
                $($col,)*
            ],
            omitted: &[],
        }
    };
}

/// An attempt phase receipt: one shape, five tables.
macro_rules! phase_receipt {
    ($pg:literal, $tdb:literal) => {
        receipt!(
            $pg,
            $tdb,
            [
                c!("attempt_id", Same),
                c!("phase", U8),
                c!("request_digest", Same),
                c!("recipient_count", U8),
                c!("old_sequence", Seq),
                c!("new_sequence", Seq),
            ]
        )
    };
}

/// Every PostgreSQL table at [`crate::SOURCE_VERSION`], in migration
/// order, then td-mta's service schema; `td_mta.receiving_receipts`,
/// created by one migration and dropped by a later one, among them.
pub const TABLES: &[TableMap] = &[
    TableMap::Collapsed {
        pg: "td_mta.schema_migrations",
        into: "store_identity",
        columns: &[Column {
            tdb: "epoch",
            pg: &["store_epoch"],
            how: Same,
        }],
        omitted: &[
            Omitted {
                pg: "version",
                why: "a PostgreSQL migration's number; td-db's catalog ledger (DESIGN.md section 15) numbers its own versions from 1",
            },
            Omitted {
                pg: "checksum",
                why: "a PostgreSQL migration's SHA-256; td-db's ledger records its schema source's",
            },
        ],
    },
    TableMap::Kept {
        pg: "td_mta.config_materials",
        tdb: "config_materials",
        columns: &[
            c!("id", Same),
            c!("kind", U8),
            c!("length", U32),
            c!("checksum", Same),
        ],
        omitted: &[CHUNK_COUNT],
    },
    TableMap::Merged {
        pg: "td_mta.config_material_chunks",
        into: "config_materials",
        key: &[("material_id", "id")],
        order: "ordinal",
        column: Column {
            tdb: "content",
            pg: &["bytes"],
            how: Transform::Chunks,
        },
    },
    TableMap::Kept {
        pg: "td_mta.accounts",
        tdb: "accounts",
        columns: &[c!("id", Same), c!("sequence", Seq), c!("floor", Seq)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.blob_ids",
        tdb: "blob_ids",
        columns: &[c!("account", Same), c!("id", Same)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.blobs",
        tdb: "blobs",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("length", U64),
            c!("digest", Same),
            c!("created_at", Time),
            c!("changed", Seq),
        ],
        omitted: &[CHUNK_COUNT],
    },
    TableMap::Merged {
        pg: "td_mta.blob_chunks",
        into: "blobs",
        key: &[("account", "account"), ("blob_id", "id")],
        order: "ordinal",
        column: Column {
            tdb: "body",
            pg: &["bytes"],
            how: Transform::Chunks,
        },
    },
    TableMap::Kept {
        pg: "td_mta.mailboxes",
        tdb: "mailboxes",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("name", Same),
            c!("parent_id", Same),
            c!("role", Same),
            c!("sort_order", U32),
            c!("subscribed", Bool),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.threads",
        tdb: "threads",
        columns: &[c!("account", Same), c!("id", Same), c!("changed", Seq)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.emails",
        tdb: "emails",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("blob_id", Same),
            c!("thread_id", Same),
            c!("received_at", Time),
            c!("origin", U8),
            c!("peer_family", U8),
            c!("peer_octets", Same),
            c!("gateway", Same),
            c!("tls", U8),
            c!("ehlo", Same),
            c!("reverse_path", Same),
            c!("receipt_count", U32),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.smtp_receipt_recipients",
        tdb: "smtp_receipt_recipients",
        columns: &[
            c!("account", Same),
            c!("email_id", Same),
            c!("ordinal", U32),
            c!("address", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.memberships",
        tdb: "memberships",
        columns: &[
            c!("account", Same),
            c!("email_id", Same),
            c!("mailbox_id", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.keywords",
        tdb: "keywords",
        columns: &[
            c!("account", Same),
            c!("email_id", Same),
            c!("keyword", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.thread_anchors",
        tdb: "thread_anchors",
        columns: &[
            c!("account", Same),
            c!("message_id", Same),
            c!("email_id", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.submissions",
        tdb: "submissions",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("email_id", Same),
            c!("thread_id", Same),
            c!("identity_id", Same),
            c!("transmitted_blob_id", Same),
            c!("reverse_path", Same),
            c!("send_at", Time),
            c!("expires_at", Time),
            c!("recipient_count", U32),
            c!("completed_at", Time),
            c!("notification", U8),
            c!("notification_email_id", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.recipients",
        tdb: "recipients",
        columns: &[
            c!("account", Same),
            c!("submission_id", Same),
            c!("ordinal", U32),
            c!("address", Same),
            c!("state", U8),
            c!("uncertain", Bool),
            c!("attempt_id", Same),
            c!("attempt_count", U32),
            c!("last_attempt_at", Time),
            c!("phase", U8),
            c!("next_attempt_at", Time),
            c!("rcpt_reply", Same),
            c!("data_reply", Same),
            c!("reason", U8),
            c!("diagnostic", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.leases",
        tdb: "leases",
        columns: &[
            c!("account", Same),
            c!("blob_id", Same),
            c!("device_id", Same),
            c!("expires_at", Time),
            c!("uses", U8),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.imports",
        tdb: "imports",
        columns: &[
            c!("account", Same),
            c!("source_instance", Same),
            c!("source_kind", U8),
            Column {
                tdb: "source_ref",
                pg: &["source_account", "source_object"],
                how: Transform::SourceRef,
            },
            c!("source_account", Same),
            c!("source_object", Same),
            c!("local_object", Same),
            c!("historical_blob", Same),
            c!("source_digest", Same),
            c!("changed", Seq),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.changes",
        tdb: "changes",
        columns: &[
            c!("account", Same),
            c!("sequence", Seq),
            c!("operation", U32),
            c!("kind", U8),
            c!("action", U8),
            c!("object", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.devices",
        tdb: "devices",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("salt", Same),
            c!("verifier", Same),
            c!("label", Same),
            c!("created_at", Time),
            c!("creation_digest", Same),
            c!("revoked_at", Time),
            c!("revocation_id", Same),
            c!("revocation_digest", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.config_versions",
        tdb: "config_versions",
        columns: &[c!("id", Same), c!("length", U32), c!("checksum", Same)],
        omitted: &[CHUNK_COUNT],
    },
    TableMap::Merged {
        pg: "td_mta.config_version_chunks",
        into: "config_versions",
        key: &[("version_id", "id")],
        order: "ordinal",
        column: Column {
            tdb: "content",
            pg: &["bytes"],
            how: Transform::Chunks,
        },
    },
    TableMap::Kept {
        pg: "td_mta.account_bootstraps",
        tdb: "account_bootstraps",
        columns: &[c!("account", Same), c!("inbox", Same)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.config_selection",
        tdb: "config_selection",
        columns: &[
            c!("singleton", Same),
            c!("generation", Seq),
            c!("version_id", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.config_selection_receipts",
        tdb: "config_selection_receipts",
        columns: &[
            c!("operation", Same),
            c!("request_digest", Same),
            c!("generation", Seq),
            c!("version_id", Same),
        ],
        omitted: &[],
    },
    receipt!(
        "td_mta.flag_receipts",
        "flag_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
            c!("results", Same),
            c!("created_at", Time),
        ]
    ),
    TableMap::Kept {
        pg: "td_mta.account_usage",
        tdb: "account_usage",
        columns: &[
            c!("account", Same),
            c!("body_bytes", U64),
            c!("blob_count", U64),
            c!("upload_bytes", U64),
            c!("queue_bytes", U64),
            c!("queue_submissions", U64),
        ],
        omitted: &[],
    },
    receipt!(
        "td_mta.upload_receipts",
        "upload_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("blob_id", Same),
            c!("length", U32),
            c!("created_at", Time),
            c!("expires_at", Time),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
        ]
    ),
    receipt!(
        "td_mta.draft_receipts",
        "draft_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("email_id", Same),
            c!("blob_id", Same),
            c!("thread_id", Same),
            c!("mailbox_id", Same),
            c!("length", U32),
            c!("created_at", Time),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
        ]
    ),
    receipt!(
        "td_mta.mailbox_create_receipts",
        "mailbox_create_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
            c!("results", Same),
            c!("created_at", Time),
        ]
    ),
    TableMap::Dropped {
        pg: "td_mta.receiving_receipts",
        why: "dropped by PostgreSQL's own migration 43 (DROP TABLE td_mta.receiving_receipts); absent at schema 46",
    },
    receipt!(
        "td_mta.submission_receipts",
        "submission_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("submission_id", Same),
            c!("blob_id", Same),
            c!("length", U32),
            c!("send_at", Time),
            c!("expires_at", Time),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
        ]
    ),
    TableMap::Kept {
        pg: "td_mta.submission_routes",
        tdb: "submission_routes",
        columns: &[
            c!("account", Same),
            c!("submission_id", Same),
            c!("submitting_profile", Same),
            c!("route_name", Same),
            c!("destination", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.route_owners",
        tdb: "route_owners",
        columns: &[
            c!("account", Same),
            c!("route_name", Same),
            c!("destination", Same),
            c!("generation", Seq),
            c!("owner_boot", Same),
            c!("operation", Same),
            c!("last_clock", Time),
            c!("expires_at", Time),
        ],
        omitted: &[],
    },
    TableMap::Transient {
        pg: "td_mta.route_owner_receipts",
        columns: &[
            ("account", &["bytea"]),
            ("operation", &["bytea"]),
            ("request_digest", &["bytea"]),
            ("generation", &["bytea"]),
            ("claimed_at", &["bigint"]),
            ("expires_at", &["bigint"]),
        ],
        why: "Only a PostgreSQL claimant can inspect its grant. The fenced process cannot resume in the imported epoch. New claims use td-db transaction receipts.",
    },
    TableMap::Kept {
        pg: "td_mta.submission_attempts",
        tdb: "submission_attempts",
        columns: &[
            c!("account", Same),
            c!("attempt_id", Same),
            c!("request_digest", Same),
            c!("submission_id", Same),
            c!("route_name", Same),
            c!("destination", Same),
            c!("owner_boot", Same),
            c!("owner_operation", Same),
            c!("generation", Seq),
            c!("prepared_at", Time),
            c!("ordinals", Same),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
            c!("active", Same),
        ],
        omitted: &[],
    },
    receipt!(
        "td_mta.attempt_recovery_receipts",
        "attempt_recovery_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("attempt_id", Same),
            c!("recipient_count", U8),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
        ]
    ),
    phase_receipt!("td_mta.attempt_phase_receipts", "attempt_phase_receipts"),
    phase_receipt!(
        "td_mta.attempt_acceptance_receipts",
        "attempt_acceptance_receipts"
    ),
    phase_receipt!("td_mta.attempt_refusal_receipts", "attempt_refusal_receipts"),
    phase_receipt!("td_mta.attempt_rcpt_receipts", "attempt_rcpt_receipts"),
    phase_receipt!("td_mta.attempt_command_receipts", "attempt_command_receipts"),
    receipt!(
        "td_mta.submission_expiry_receipts",
        "submission_expiry_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("submission_id", Same),
            c!("recipient_count", U32),
            c!("cutoff_at", Time),
            c!("published_at", Time),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
        ]
    ),
    TableMap::Kept {
        pg: "td_mta.queue_expiry_progress",
        tdb: "queue_expiry_progress",
        columns: &[c!("singleton", Same), c!("published_at", Time)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.route_health",
        tdb: "route_health",
        columns: &[
            c!("account", Same),
            c!("route_name", Same),
            c!("destination", Same),
            c!("revision", Seq),
            c!("failure_count", U32),
            c!("reason", U8),
            c!("failed_at", Time),
            c!("next_at", Time),
            c!("repair_generation", Seq),
        ],
        omitted: &[],
    },
    receipt!(
        "td_mta.route_health_receipts",
        "route_health_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("route_name", Same),
            c!("destination", Same),
            c!("action", U8),
            c!("old_revision", Seq),
            c!("new_revision", Seq),
            c!("failure_count", U32),
            c!("reason", U8),
            c!("failed_at", Time),
            c!("next_at", Time),
            c!("repair_generation", Seq),
        ]
    ),
    receipt!(
        "td_mta.submission_cancel_receipts",
        "submission_cancel_receipts",
        [
            c!("operation", Same),
            c!("request_digest", Same),
            c!("submission_id", Same),
            c!("recipient_count", U16),
            c!("changed_count", U16),
            c!("completed_at", Time),
            c!("old_sequence", Seq),
            c!("new_sequence", Seq),
            c!("created_at", Time),
        ]
    ),
    TableMap::Kept {
        pg: "td_mta.attempt_final_reservations",
        tdb: "attempt_final_reservations",
        columns: &[
            c!("account", Same),
            c!("attempt_id", Same),
            c!("ordinals", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.runtime_barrier",
        tdb: "runtime_barrier",
        columns: &[c!("singleton", Same), c!("blocked", Same)],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.application_log_state",
        tdb: "application_log_state",
        columns: &[
            c!("singleton", Same),
            c!("next_id", U64),
            c!("window_ms", Time),
            c!("used", U16),
            c!("suppressed", U64),
            c!("evicted", U64),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.application_logs",
        tdb: "application_logs",
        columns: &[
            c!("slot", U16),
            c!("id", U64),
            c!("recorded_ms", Time),
            c!("profile", Same),
            c!("event", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.acme_profiles",
        tdb: "acme_profiles",
        columns: &[
            c!("slot", U8),
            c!("profile", Same),
            c!("settings_hash", Same),
            c!("revision", U64),
            c!("owner", Same),
            c!("lease_until", Transform::Timestamptz),
            c!("state", Same),
            c!("active_generation", U64),
            c!("chain", Transform::ToBlobOrNull),
            c!("key", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.blob_summaries",
        tdb: "blob_summaries",
        columns: &[
            c!("account", Same),
            c!("blob_id", Same),
            c!("version", U32),
            c!("body_length", U32),
            c!("body_digest", Same),
            Column {
                tdb: "field",
                pg: &["fields"],
                how: Transform::Elements {
                    table: "blob_summary_fields",
                    ordinal: "ordinal",
                },
            },
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.blob_interpretations",
        tdb: "blob_interpretations",
        columns: &[
            c!("account", Same),
            c!("blob_id", Same),
            c!("version", U32),
            c!("body_length", U32),
            c!("body_digest", Same),
            c!("header_bytes", U32),
            c!("part_table", ToBlob),
            c!("chunk_hashes", Same),
            c!("manifest_digest", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.blob_search",
        tdb: "blob_search",
        columns: &[
            c!("account", Same),
            c!("blob_id", Same),
            c!("version", U32),
            c!("body_length", U64),
            c!("body_digest", Same),
            c!("fields", ToBlob),
            c!("fields_digest", Same),
            c!("candidate_text", ToBlob),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_source",
        tdb: "replica_source",
        columns: &[
            c!("singleton", Same),
            c!("origin", Same),
            c!("source_epoch", Same),
            c!("protocol", U8),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_accounts",
        tdb: "replica_accounts",
        columns: &[
            c!("account", Same),
            c!("source", Same),
            c!("seed_digest", Same),
            c!("body_limit", U64),
            c!("blob_limit", U64),
            c!("email_limit", U64),
            c!("receipt_limit", U64),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_progress",
        tdb: "replica_progress",
        columns: &[
            c!("account", Same),
            c!("generation", Seq),
            c!("email_cursor", Seq),
            c!("mailbox_checkpoint", Seq),
            c!("inventory_base", Seq),
            c!("inventory_cursor", Same),
            c!("inventory_complete", Same),
            c!("email_count", U64),
            c!("receipt_count", U64),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_pending",
        tdb: "replica_pending",
        columns: &[
            c!("account", Same),
            c!("generation", Seq),
            c!("page", Seq),
            c!("kind", U8),
            c!("observed", Seq),
            c!("ids", Same),
            c!("done", Same),
            c!("next_cursor", Same),
            c!("next_state", Seq),
            c!("more", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_mailbox_receipts",
        tdb: "replica_mailbox_receipts",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("observed", Seq),
            c!("present", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_email_receipts",
        tdb: "replica_email_receipts",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("generation", Seq),
            c!("observed", Seq),
            c!("digest", Same),
            c!("present", Same),
            c!("identity", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.replica_blob_identities",
        tdb: "replica_blob_identities",
        columns: &[
            c!("account", Same),
            c!("id", Same),
            c!("length", U64),
            c!("digest", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.email_authentication",
        tdb: "email_authentication",
        columns: &[
            c!("account", Same),
            c!("email_id", Same),
            c!("spf_result", Same),
            c!("spf_domain", Same),
            c!("spf_helo", Same),
            c!("dkim_complete", Same),
            c!("dmarc_result", Same),
            c!("dmarc_author", Same),
            c!("dmarc_policy_domain", Same),
            c!("dmarc_policy", Same),
            c!("dmarc_strict_spf", Same),
            c!("dmarc_strict_dkim", Same),
            c!("dmarc_aligned", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta.email_dkim_signatures",
        tdb: "email_dkim_signatures",
        columns: &[
            c!("account", Same),
            c!("email_id", Same),
            c!("ordinal", U32),
            c!("result", Same),
            c!("algorithm", Same),
            c!("domain", Same),
            c!("selector", Same),
            c!("key_bits", U16),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta_service.material_bindings",
        tdb: "material_bindings",
        columns: &[
            c!("login", Same),
            c!("version_id", Same),
            c!("material_id", Same),
        ],
        omitted: &[],
    },
    TableMap::Kept {
        pg: "td_mta_service.certificate_bindings",
        tdb: "certificate_bindings",
        columns: &[
            c!("login", Same),
            c!("version_id", Same),
            c!("profile", Same),
        ],
        omitted: &[],
    },
];

/// Indexes `mail.tdb` declares that PostgreSQL has none of. td-db's
/// foreign key needs its columns to lead the primary key or an index
/// (the `_fk` three), and a td-db lookup reads only by a key's order:
/// `emails_received_asc` serves the ascending email page in
/// PostgreSQL's (received_at, id) order, which `emails_received_order`
/// (received_at descending) cannot, `imports_local` the lookups by
/// local object that imports' hashed key no longer orders, and
/// `recipients_due` the relay's due scan, which reads a submission's
/// earliest due recipient where PostgreSQL aggregates min().
/// `emails_thread_received` and the two `submissions_sent_` indexes
/// serve Thread/get's and EmailSubmission/query's orders, which
/// PostgreSQL sorted. The queue's: `submission_attempts_prepared`
/// orders attempt reclamation's oldest-first walk;
/// `attempt_recovery_receipts_attempt` finds the recovery receipts
/// a reclaimed or retired attempt deletes, keyed by operation;
/// `route_health_receipts_route` orders a route's repair receipts by
/// revision, for keeping the newest four and deleting a retired
/// row's; `submission_attempts_submission` and the three `_submission`
/// receipt indexes find a retired submission's attempts and receipts;
/// `leases_expiry`, `submissions_expiry` and `submissions_completed`
/// serve lease reclamation's, queue expiry's and retention's orders,
/// which PostgreSQL sorted; and `recipients_pending`, partial on
/// PostgreSQL's pending predicate, reads a submission's pending
/// recipients without walking its final ones. `recipients_expired`
/// counts just the recipients expired at a sequence or in a batch.
/// Receipt age indexes bound expiry by the number deleted even
/// with a large live set. The submission receipt indexes also order by age within a
/// submission for retention's preliminary sweep. Partial device indexes
/// separate the active quota and recovery check from revocation expiry.
/// Only leased routes enter expiry and recovery scans.
pub const ADDED_INDEXES: &[&str] = &[
    "route_leases",
    "devices_active",
    "devices_revoked",
    "config_selection_version_id_fk",
    "config_selection_receipts_version_id_fk",
    "replica_accounts_source_fk",
    "emails_received_asc",
    "imports_local",
    "recipients_due",
    "emails_thread_received",
    "submissions_sent_asc",
    "submissions_sent_order",
    "submission_attempts_prepared",
    "attempt_recovery_receipts_attempt",
    "route_health_receipts_route",
    "leases_expiry",
    "submissions_expiry",
    "submissions_completed",
    "recipients_pending",
    "recipients_expired",
    "flag_receipts_age",
    "draft_receipts_age",
    "mailbox_create_receipts_age",
    "upload_receipts_age",
    "submission_receipts_age",
    "submission_cancel_receipts_age",
    "submission_expiry_receipts_age",
    "submission_attempts_submission",
    "submission_receipts_submission",
    "submission_cancel_receipts_submission",
    "submission_expiry_receipts_submission",
];

/// A td-db table no PostgreSQL table fills: td-db's statements keep it
/// from other rows, and the converter computes it from the converted
/// rows as `rule` says. Its columns, keys and checks are td-db's own.
#[derive(Clone, Copy, Debug)]
pub struct Derived {
    pub tdb: &'static str,
    pub rule: &'static str,
}

/// The derived tables: Mailbox/get's counts, which PostgreSQL computed
/// at each read (td-mta's postgres_mailboxes.rs MAILBOXES, `counts`).
/// An email is unread when it holds neither the `$seen` nor the
/// `$draft` keyword. `mailbox_threads` before `mailbox_counts`, which
/// is its sum. Keeping them makes a flag batch's row writes depend on
/// its emails' memberships; [`crate::fit`] is the rule td-mta holds a
/// batch to before it sends it.
pub const DERIVED: &[Derived] = &[
    Derived {
        tdb: "mailbox_threads",
        rule: "one row for each (account, mailbox_id, thread_id) that a \
               membership's mailbox and its email's thread_id give: total \
               the memberships, unread those whose email is unread",
    },
    Derived {
        tdb: "mailbox_counts",
        rule: "one row for each mailbox with a mailbox_threads row, none \
               for another: total and unread the sums of its \
               mailbox_threads rows', threads their count, unread_threads \
               the count of those with unread above 0",
    },
];

/// Integer columns wider than their own check needs, because a
/// statement writes them from a `for` loop's ordinal, a `u32`, and
/// td-db converts no integer type to another: (PostgreSQL table,
/// column, width). The check keeps the bound. blob_summary_fields'
/// `ordinal`, which [`Transform::Elements`] fills, is `u32` for the
/// same reason.
pub const WIDENED: &[(&str, &str, Width)] = &[
    ("td_mta.smtp_receipt_recipients", "ordinal", Width::U32),
    ("td_mta.recipients", "ordinal", Width::U32),
    ("td_mta.changes", "operation", Width::U32),
    ("td_mta.email_dkim_signatures", "ordinal", Width::U32),
    // submission_publish stores its recipients' `count(*)`, a u32.
    ("td_mta.submissions", "recipient_count", Width::U32),
    // expiry_receipt_stage compares against count(*), a u32.
    (
        "td_mta.submission_expiry_receipts",
        "recipient_count",
        Width::U32,
    ),
    // receive_deliver stores its recipients' len(), a u32.
    ("td_mta.emails", "receipt_count", Width::U32),
    // blobs_retire subtracts a blob's length from account_usage's u64
    // byte counts, and a search compares blob_search's with it.
    ("td_mta.blobs", "length", Width::U64),
    ("td_mta.blob_search", "body_length", Width::U64),
    // replica_blob_add holds a reused body's identity to the blob's
    // length, a u64.
    ("td_mta.replica_blob_identities", "length", Width::U64),
    // blob_summaries' and blob_interpretations' body_length stay u32,
    // their own check's width: no statement compares them with
    // blobs.length or computes with them (td-mta compares them in
    // Rust), so nothing needs them wider.
];

/// PostgreSQL `ON DELETE CASCADE` foreign keys td-db holds as plain
/// ones, (child, parent). A cascade is planned at its bound for every
/// parent row deleted, so smtp_receipt_recipients' 1,000 would cap an
/// email destroy at two emails a call. Each statement that deletes the
/// parent deletes these children first, within bounds it declares, and
/// the foreign key's check at the transaction's end refuses one that
/// left any.
pub const EXPLICIT_CASCADES: &[(&str, &str)] =
    &[("td_mta.smtp_receipt_recipients", "td_mta.emails")];

const PATTERN_CHECKED: &str = "td-mta's config::values::profile_name, which every configured profile and route name passes before it is stored";
const CHUNKS: &str = "the converter's Chunks transform";

/// Every PostgreSQL check and foreign key td-db does not hold.
pub const UNCARRIED: &[Uncarried] = &[
    Uncarried {
        pg: "td_mta.schema_migrations",
        constraint: "version pg_catalog.int4 PRIMARY KEY CHECK (version > 0)",
        why: Why::OmittedColumn,
        enforced_by: "td-db's catalog ledger, which replaces the migration numbers",
    },
    Uncarried {
        pg: "td_mta.schema_migrations",
        constraint: "checksum pg_catalog.bytea NOT NULL CHECK (pg_catalog.octet_length(checksum) = 32)",
        why: Why::OmittedColumn,
        enforced_by: "td-db's catalog ledger, which records its schema source's SHA-256",
    },
    Uncarried {
        pg: "td_mta.config_materials",
        constraint: "chunk_count pg_catalog.int2 NOT NULL CHECK (chunk_count BETWEEN 0 AND 2)",
        why: Why::OmittedColumn,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_materials",
        constraint: "CHECK (chunk_count = (length + 65535) / 65536)",
        why: Why::Division,
        enforced_by: "the converter, which requires the content's length to equal `length`; td-mta's postgres_materials::read checks the length and checksum of what it reads",
    },
    Uncarried {
        pg: "td_mta.config_material_chunks",
        constraint: "material_id pg_catalog.bytea NOT NULL REFERENCES td_mta.config_materials(id)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_material_chunks",
        constraint: "CHECK (ordinal BETWEEN 0 AND 1)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_material_chunks",
        constraint: "CHECK (pg_catalog.octet_length(bytes) BETWEEN 1 AND 65536)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.blobs",
        constraint: "chunk_count bigint NOT NULL CHECK(chunk_count=(length+65535)/65536)",
        why: Why::Division,
        enforced_by: "the converter, which requires the body's length to equal `length` and its SHA-256 `digest`; td-db stores a blob under its SHA-256",
    },
    Uncarried {
        pg: "td_mta.blob_chunks",
        constraint: "account bytea NOT NULL CHECK(octet_length(account)=16)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.blob_chunks",
        constraint: "blob_id bytea NOT NULL CHECK(octet_length(blob_id)=16)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.blob_chunks",
        constraint: "CHECK(ordinal BETWEEN 0 AND 1023)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.blob_chunks",
        constraint: "bytes bytea NOT NULL CHECK(octet_length(bytes) BETWEEN 1 AND 65536)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.blob_chunks",
        constraint: "FOREIGN KEY(account,blob_id) REFERENCES td_mta.blobs(account,id)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_versions",
        constraint: "chunk_count pg_catalog.int2 NOT NULL CHECK (chunk_count BETWEEN 1 AND 33)",
        why: Why::OmittedColumn,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_versions",
        constraint: "CHECK (chunk_count = (length + 65535) / 65536)",
        why: Why::Division,
        enforced_by: "the converter, which requires the content's length to equal `length`; td-mta's postgres_configuration_store checks the length and checksum of what it reads",
    },
    Uncarried {
        pg: "td_mta.imports",
        constraint: "PRIMARY KEY(account,source_instance,source_kind,source_account,source_object)",
        why: Why::Digest,
        enforced_by: "the converter, which refuses two rows whose source_ref is equal, and td-mta's import lookups, which find a row by source_ref and recheck its source_account and source_object",
    },
    Uncarried {
        pg: "td_mta.config_version_chunks",
        constraint: "version_id pg_catalog.bytea NOT NULL REFERENCES td_mta.config_versions(id)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_version_chunks",
        constraint: "CHECK (ordinal BETWEEN 0 AND 32)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.config_version_chunks",
        constraint: "CHECK (pg_catalog.octet_length(bytes) BETWEEN 1 AND 65536)",
        why: Why::Merged,
        enforced_by: CHUNKS,
    },
    Uncarried {
        pg: "td_mta.mailbox_create_receipts",
        constraint: "CHECK(octet_length(results)<=4352 AND octet_length(results)%17=0)",
        why: Why::Modulo,
        enforced_by: "td-mta's postgres_mailbox_set, which decodes stored results as 17-byte entries and refuses another length",
    },
    Uncarried {
        pg: "td_mta.submission_routes",
        constraint: "CHECK(submitting_profile ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.submission_routes",
        constraint: "CHECK(route_name ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.route_owners",
        constraint: "CHECK(route_name ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.submission_attempts",
        constraint: "CHECK(route_name ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.submission_attempts",
        constraint: "CHECK(octet_length(ordinals) BETWEEN 4 AND 400 AND octet_length(ordinals)%4=0)",
        why: Why::Modulo,
        enforced_by: "td-mta's postgres_attempts, which decodes ordinals as 4-byte entries and refuses another length",
    },
    Uncarried {
        pg: "td_mta.route_health",
        constraint: "CHECK(route_name ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.route_health_receipts",
        constraint: "CHECK(route_name ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.attempt_final_reservations",
        constraint: "CHECK(octet_length(ordinals) BETWEEN 4 AND 400 AND octet_length(ordinals)%4=0)",
        why: Why::Modulo,
        enforced_by: "td-mta's postgres_attempt_phases, which decodes reserved ordinals as 4-byte entries and refuses another length",
    },
    Uncarried {
        pg: "td_mta.application_logs",
        constraint: "CHECK(profile ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.acme_profiles",
        constraint: "CHECK (profile ~ '^[a-z][a-z0-9_-]{0,63}$')",
        why: Why::Pattern,
        enforced_by: PATTERN_CHECKED,
    },
    Uncarried {
        pg: "td_mta.acme_profiles",
        constraint: "CHECK (pg_catalog.octet_length(chain)<=65536)",
        why: Why::BlobLength,
        enforced_by: "td-mta's postgres_acme, which bounds a chain before it publishes one",
    },
    Uncarried {
        pg: "td_mta.acme_profiles",
        constraint: "OR (active_generation>0 AND pg_catalog.octet_length(chain)>0",
        why: Why::BlobLength,
        enforced_by: "the converter, which maps an empty chain to null; td-mta's postgres_acme, which refuses an active chain outside 1..65,536 bytes when it reads one (Active::from_columns)",
    },
    Uncarried {
        pg: "td_mta.blob_summaries",
        constraint: "CHECK(array_ndims(fields)=1 AND array_lower(fields,1)=1 AND cardinality(fields)=4 AND array_position(fields,NULL) IS NULL AND octet_length(fields[1]) BETWEEN 1 AND 16384 AND octet_length(fields[2]) BETWEEN 1 AND 16384 AND octet_length(fields[3]) BETWEEN 1 AND 16384 AND octet_length(fields[4]) BETWEEN 1 AND 16384)",
        why: Why::ChildCount,
        enforced_by: "td-mta's postgres_summaries, which uses a summary only with all four fields; each field's bounds and its ordinal are blob_summary_fields checks",
    },
    Uncarried {
        pg: "td_mta.blob_interpretations",
        constraint: "CHECK(octet_length(part_table) BETWEEN 56 AND 57344 AND octet_length(part_table)%56=0)",
        why: Why::BlobLength,
        enforced_by: "td-mta's postgres_mime_evidence, which decodes the part table as 56-byte records and refuses another length",
    },
    Uncarried {
        pg: "td_mta.blob_interpretations",
        constraint: "CHECK(octet_length(chunk_hashes) BETWEEN 0 AND 32768 AND octet_length(chunk_hashes)=((body_length+65535)/65536)*32)",
        why: Why::Division,
        enforced_by: "td-mta's postgres_mime_evidence, which requires one 32-byte hash per 64 KiB chunk of the body",
    },
    Uncarried {
        pg: "td_mta.blob_search",
        constraint: "CHECK(octet_length(fields) <= 8650752)",
        why: Why::BlobLength,
        enforced_by: "td-mta's postgres_search, which bounds the fields before it stores them and refuses longer ones it reads",
    },
    Uncarried {
        pg: "td_mta.blob_search",
        constraint: "CHECK(candidate_text IS NULL OR octet_length(candidate_text) <= 8454144)",
        why: Why::BlobLength,
        enforced_by: "td-mta's postgres_search_prepare, which bounds the candidate text before it stores it",
    },
    Uncarried {
        pg: "td_mta.blob_search",
        constraint: "ADD COLUMN candidate_text text COLLATE \"C\"",
        why: Why::Typing,
        enforced_by: "the converter, which copies PostgreSQL text, UTF-8 without NUL by construction; td-mta's postgres_search_prepare, which writes it from UTF-8 it built; a search only reads candidates and rechecks them",
    },
    Uncarried {
        pg: "td_mta.replica_pending",
        constraint: "CHECK(octet_length(ids)<=16384 AND octet_length(ids)%16=0)",
        why: Why::Modulo,
        enforced_by: "td-mta's postgres_replica_progress, which decodes ids as 16-byte entries and refuses another length",
    },
];
