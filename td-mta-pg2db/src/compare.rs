//! `compare`: the imported store against PostgreSQL by a second code
//! path. The store is read back through td-db's own exporter
//! (`td_db_server::logical::export_store`) and its reader, which checks
//! every frame, row and blob; PostgreSQL through the per-table
//! statements below, written apart from the converter's mapping walk:
//! each yields one table's td-db columns in key order, PostgreSQL doing
//! the transforms itself (a blob as its SHA-256, a flag as a boolean, a
//! lease's end rounded up to milliseconds, imports' key hashed). Values
//! are compared one by one, decoded by the td-db column's type alone; the
//! first difference is said and stops the comparison.
//!
//! The derived counters are compared with PostgreSQL's own aggregate:
//! `mailbox_counts` with td-mta's MAILBOXES `counts` (postgres_mailboxes.rs),
//! grouped by account and mailbox, and `mailbox_threads` with the same
//! memberships grouped by thread.

use crate::error::Error;
use crate::ledger;
use crate::source::{Cursor, Login, Source};
use core::fmt;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use td_alloc::{Budget, BudgetVec};
use td_db::export::{self, Item, BODY_MAX};
use td_db::types::{Type, Value, TABLE_COLUMNS};
use td_postgres::{DecodeError, RowRef};

/// What a comparison read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compared {
    pub tables: u64,
    pub rows: u64,
    /// The mailbox_counts rows held to MAILBOXES.
    pub counters: u64,
}

/// MAILBOXES' `counts` (td-mta postgres_mailboxes.rs), its aggregates
/// as td-mta writes them, over every account: grouped by account and
/// mailbox, without the read-time `valid` check, which needs a
/// snapshot's sequence and no stored row carries.
pub const COUNTS_SQL: &str = "SELECT m.account, m.mailbox_id, count(*) AS total, \
     count(*) FILTER (WHERE s.email_id IS NULL AND d.email_id IS NULL) AS unread, \
     count(DISTINCT e.thread_id) AS threads, \
     count(DISTINCT e.thread_id) FILTER (WHERE s.email_id IS NULL AND d.email_id IS NULL) AS unread_threads \
     FROM td_mta.memberships m \
     LEFT JOIN td_mta.emails e ON e.account=m.account AND e.id=m.email_id \
     LEFT JOIN td_mta.threads t ON t.account=e.account AND t.id=e.thread_id \
     LEFT JOIN td_mta.keywords s ON s.account=e.account AND s.email_id=e.id AND s.keyword='$seen' \
     LEFT JOIN td_mta.keywords d ON d.account=e.account AND d.email_id=e.id AND d.keyword='$draft' \
     GROUP BY m.account, m.mailbox_id ORDER BY m.account, m.mailbox_id";

/// The same memberships per (account, mailbox, thread).
const THREADS_SQL: &str = "SELECT m.account, m.mailbox_id, e.thread_id, count(*), \
     count(*) FILTER (WHERE s.email_id IS NULL AND d.email_id IS NULL) \
     FROM td_mta.memberships m \
     LEFT JOIN td_mta.emails e ON e.account=m.account AND e.id=m.email_id \
     LEFT JOIN td_mta.keywords s ON s.account=e.account AND s.email_id=e.id AND s.keyword='$seen' \
     LEFT JOIN td_mta.keywords d ON d.account=e.account AND d.email_id=e.id AND d.keyword='$draft' \
     GROUP BY m.account, m.mailbox_id, e.thread_id ORDER BY m.account, m.mailbox_id, e.thread_id";

/// A chunked body's SHA-256: the empty blob's when it has no chunk.
macro_rules! chunks_sha {
    ($table:literal, $where:literal) => {
        concat!(
            "(SELECT pg_catalog.sha256(coalesce(pg_catalog.string_agg(c.bytes, ''::bytea ",
            "ORDER BY c.ordinal), ''::bytea)) FROM ",
            $table,
            " c WHERE ",
            $where,
            ")"
        )
    };
}

/// Every td-db table and the statement that reads it from PostgreSQL:
/// its columns in td-db's order, its rows in td-db's key order (text
/// bytewise).
pub const QUERIES: &[(&str, &str)] = &[
    (
        "account_bootstraps",
        "SELECT account, inbox FROM td_mta.account_bootstraps ORDER BY account",
    ),
    (
        "account_usage",
        "SELECT account, body_bytes, blob_count, upload_bytes, queue_bytes, queue_submissions \
         FROM td_mta.account_usage ORDER BY account",
    ),
    (
        "accounts",
        "SELECT id, sequence, floor FROM td_mta.accounts ORDER BY id",
    ),
    (
        "acme_profiles",
        "SELECT slot, profile, settings_hash, revision, owner, \
         pg_catalog.ceil(pg_catalog.extract('epoch', lease_until) * 1000)::int8, state, \
         active_generation, \
         CASE WHEN pg_catalog.octet_length(chain) = 0 THEN NULL ELSE pg_catalog.sha256(chain) END, \
         key FROM td_mta.acme_profiles ORDER BY slot",
    ),
    (
        "application_log_state",
        "SELECT singleton, next_id, window_ms, used, suppressed, evicted \
         FROM td_mta.application_log_state ORDER BY singleton",
    ),
    (
        "application_logs",
        "SELECT slot, id, recorded_ms, profile, event FROM td_mta.application_logs ORDER BY slot",
    ),
    (
        "attempt_acceptance_receipts",
        "SELECT account, attempt_id, phase, request_digest, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_acceptance_receipts ORDER BY account, attempt_id, phase",
    ),
    (
        "attempt_command_receipts",
        "SELECT account, attempt_id, phase, request_digest, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_command_receipts ORDER BY account, attempt_id, phase",
    ),
    (
        "attempt_final_reservations",
        "SELECT account, attempt_id, ordinals FROM td_mta.attempt_final_reservations \
         ORDER BY account, attempt_id",
    ),
    (
        "attempt_phase_receipts",
        "SELECT account, attempt_id, phase, request_digest, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_phase_receipts ORDER BY account, attempt_id, phase",
    ),
    (
        "attempt_rcpt_receipts",
        "SELECT account, attempt_id, phase, request_digest, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_rcpt_receipts ORDER BY account, attempt_id, phase",
    ),
    (
        "attempt_recovery_receipts",
        "SELECT account, operation, request_digest, attempt_id, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_recovery_receipts ORDER BY account, operation",
    ),
    (
        "attempt_refusal_receipts",
        "SELECT account, attempt_id, phase, request_digest, recipient_count, old_sequence, \
         new_sequence FROM td_mta.attempt_refusal_receipts ORDER BY account, attempt_id, phase",
    ),
    (
        "blob_ids",
        "SELECT account, id FROM td_mta.blob_ids ORDER BY account, id",
    ),
    (
        "blob_interpretations",
        "SELECT account, blob_id, version, body_length, body_digest, header_bytes, \
         pg_catalog.sha256(part_table), chunk_hashes, manifest_digest \
         FROM td_mta.blob_interpretations ORDER BY account, blob_id",
    ),
    (
        "blob_search",
        "SELECT account, blob_id, version, body_length, body_digest, pg_catalog.sha256(fields), \
         fields_digest, pg_catalog.sha256(pg_catalog.convert_to(candidate_text, 'UTF8')) \
         FROM td_mta.blob_search ORDER BY account, blob_id",
    ),
    (
        "blob_summaries",
        "SELECT account, blob_id, version, body_length, body_digest FROM td_mta.blob_summaries \
         ORDER BY account, blob_id",
    ),
    (
        "blob_summary_fields",
        "SELECT s.account, s.blob_id, f.o - 1, f.field FROM td_mta.blob_summaries s \
         CROSS JOIN LATERAL pg_catalog.unnest(s.fields) WITH ORDINALITY AS f(field, o) \
         ORDER BY s.account, s.blob_id, f.o",
    ),
    (
        "blobs",
        concat!(
            "SELECT b.account, b.id, b.length, b.digest, b.created_at, b.changed, ",
            chunks_sha!(
                "td_mta.blob_chunks",
                "c.account = b.account AND c.blob_id = b.id"
            ),
            " FROM td_mta.blobs b ORDER BY b.account, b.id"
        ),
    ),
    (
        "certificate_bindings",
        "SELECT login, version_id, profile FROM td_mta_service.certificate_bindings \
         ORDER BY login COLLATE \"C\", profile COLLATE \"C\"",
    ),
    (
        "changes",
        "SELECT account, sequence, operation, kind, action, object FROM td_mta.changes \
         ORDER BY account, sequence, operation",
    ),
    (
        "config_materials",
        concat!(
            "SELECT m.id, m.kind, m.length, m.checksum, ",
            chunks_sha!("td_mta.config_material_chunks", "c.material_id = m.id"),
            " FROM td_mta.config_materials m ORDER BY m.id"
        ),
    ),
    (
        "config_selection",
        "SELECT singleton, generation, version_id FROM td_mta.config_selection ORDER BY singleton",
    ),
    (
        "config_selection_receipts",
        "SELECT operation, request_digest, generation, version_id \
         FROM td_mta.config_selection_receipts ORDER BY operation",
    ),
    (
        "config_versions",
        concat!(
            "SELECT v.id, v.length, v.checksum, ",
            chunks_sha!("td_mta.config_version_chunks", "c.version_id = v.id"),
            " FROM td_mta.config_versions v ORDER BY v.id"
        ),
    ),
    (
        "devices",
        "SELECT account, id, salt, verifier, label, created_at, creation_digest, revoked_at, \
         revocation_id, revocation_digest FROM td_mta.devices ORDER BY account, id",
    ),
    (
        "draft_receipts",
        "SELECT account, operation, request_digest, email_id, blob_id, thread_id, mailbox_id, \
         length, created_at, old_sequence, new_sequence FROM td_mta.draft_receipts \
         ORDER BY account, operation",
    ),
    (
        "email_authentication",
        "SELECT account, email_id, spf_result, spf_domain, spf_helo, dkim_complete, \
         dmarc_result, dmarc_author, dmarc_policy_domain, dmarc_policy, dmarc_strict_spf, \
         dmarc_strict_dkim, dmarc_aligned FROM td_mta.email_authentication \
         ORDER BY account, email_id",
    ),
    (
        "email_dkim_signatures",
        "SELECT account, email_id, ordinal, result, algorithm, domain, selector, key_bits \
         FROM td_mta.email_dkim_signatures ORDER BY account, email_id, ordinal",
    ),
    (
        "emails",
        "SELECT account, id, blob_id, thread_id, received_at, origin, peer_family, peer_octets, \
         gateway, tls, ehlo, reverse_path, receipt_count, changed FROM td_mta.emails \
         ORDER BY account, id",
    ),
    (
        "flag_receipts",
        "SELECT account, operation, request_digest, old_sequence, new_sequence, results, \
         created_at FROM td_mta.flag_receipts ORDER BY account, operation",
    ),
    (
        "imports",
        "SELECT account, source_instance, source_kind, source_ref, source_account, \
         source_object, local_object, historical_blob, source_digest, changed FROM (\
         SELECT *, pg_catalog.sha256(\
         pg_catalog.int2send(pg_catalog.octet_length(source_account)::int2) || source_account \
         || pg_catalog.int2send(pg_catalog.octet_length(source_object)::int2) \
         || source_object) AS source_ref FROM td_mta.imports) i \
         ORDER BY account, source_instance, source_kind, source_ref",
    ),
    (
        "keywords",
        "SELECT account, email_id, keyword, changed FROM td_mta.keywords \
         ORDER BY account, email_id, keyword COLLATE \"C\"",
    ),
    (
        "leases",
        "SELECT account, blob_id, device_id, expires_at, uses, changed FROM td_mta.leases \
         ORDER BY account, blob_id",
    ),
    ("mailbox_counts", COUNTS_SQL),
    (
        "mailbox_create_receipts",
        "SELECT account, operation, request_digest, old_sequence, new_sequence, results, \
         created_at FROM td_mta.mailbox_create_receipts ORDER BY account, operation",
    ),
    ("mailbox_threads", THREADS_SQL),
    (
        "mailboxes",
        "SELECT account, id, name, parent_id, role, sort_order, \
         CASE subscribed WHEN 0 THEN false WHEN 1 THEN true END, changed \
         FROM td_mta.mailboxes ORDER BY account, id",
    ),
    (
        "material_bindings",
        "SELECT login, version_id, material_id FROM td_mta_service.material_bindings \
         ORDER BY login COLLATE \"C\", material_id",
    ),
    (
        "memberships",
        "SELECT account, email_id, mailbox_id, changed FROM td_mta.memberships \
         ORDER BY account, email_id, mailbox_id",
    ),
    (
        "queue_expiry_progress",
        "SELECT singleton, published_at FROM td_mta.queue_expiry_progress ORDER BY singleton",
    ),
    (
        "recipients",
        "SELECT account, submission_id, ordinal, address, state, \
         CASE uncertain WHEN 0 THEN false WHEN 1 THEN true END, attempt_id, attempt_count, \
         last_attempt_at, phase, next_attempt_at, rcpt_reply, data_reply, reason, diagnostic, \
         changed FROM td_mta.recipients ORDER BY account, submission_id, ordinal",
    ),
    (
        "replica_accounts",
        "SELECT account, source, seed_digest, body_limit, blob_limit, email_limit, \
         receipt_limit FROM td_mta.replica_accounts ORDER BY account",
    ),
    (
        "replica_blob_identities",
        "SELECT account, id, length, digest FROM td_mta.replica_blob_identities \
         ORDER BY account, id",
    ),
    (
        "replica_email_receipts",
        "SELECT account, id, generation, observed, digest, present, identity \
         FROM td_mta.replica_email_receipts ORDER BY account, id",
    ),
    (
        "replica_mailbox_receipts",
        "SELECT account, id, observed, present FROM td_mta.replica_mailbox_receipts \
         ORDER BY account, id",
    ),
    (
        "replica_pending",
        "SELECT account, generation, page, kind, observed, ids, done, next_cursor, next_state, \
         more FROM td_mta.replica_pending ORDER BY account",
    ),
    (
        "replica_progress",
        "SELECT account, generation, email_cursor, mailbox_checkpoint, inventory_base, \
         inventory_cursor, inventory_complete, email_count, receipt_count \
         FROM td_mta.replica_progress ORDER BY account",
    ),
    (
        "replica_source",
        "SELECT singleton, origin, source_epoch, protocol FROM td_mta.replica_source \
         ORDER BY singleton",
    ),
    (
        "route_health",
        "SELECT account, route_name, destination, revision, failure_count, reason, failed_at, \
         next_at, repair_generation FROM td_mta.route_health \
         ORDER BY account, route_name COLLATE \"C\", destination",
    ),
    (
        "route_health_receipts",
        "SELECT account, operation, request_digest, route_name, destination, action, \
         old_revision, new_revision, failure_count, reason, failed_at, next_at, \
         repair_generation FROM td_mta.route_health_receipts ORDER BY account, operation",
    ),
    (
        "route_owner_receipts",
        "SELECT account, operation, request_digest, generation, claimed_at, expires_at \
         FROM td_mta.route_owner_receipts ORDER BY account, operation",
    ),
    (
        "route_owners",
        "SELECT account, route_name, destination, generation, owner_boot, operation, \
         last_clock, expires_at FROM td_mta.route_owners \
         ORDER BY account, route_name COLLATE \"C\"",
    ),
    (
        "runtime_barrier",
        "SELECT singleton, blocked FROM td_mta.runtime_barrier ORDER BY singleton",
    ),
    (
        "smtp_receipt_recipients",
        "SELECT account, email_id, ordinal, address FROM td_mta.smtp_receipt_recipients \
         ORDER BY account, email_id, ordinal",
    ),
    (
        "store_identity",
        "SELECT DISTINCT true, store_epoch FROM td_mta.schema_migrations",
    ),
    (
        "submission_attempts",
        "SELECT account, attempt_id, request_digest, submission_id, route_name, destination, \
         owner_boot, owner_operation, generation, prepared_at, ordinals, old_sequence, \
         new_sequence, active FROM td_mta.submission_attempts ORDER BY account, attempt_id",
    ),
    (
        "submission_cancel_receipts",
        "SELECT account, operation, request_digest, submission_id, recipient_count, \
         changed_count, completed_at, old_sequence, new_sequence, created_at \
         FROM td_mta.submission_cancel_receipts ORDER BY account, operation",
    ),
    (
        "submission_expiry_receipts",
        "SELECT account, operation, request_digest, submission_id, recipient_count, cutoff_at, \
         published_at, old_sequence, new_sequence FROM td_mta.submission_expiry_receipts \
         ORDER BY account, operation",
    ),
    (
        "submission_receipts",
        "SELECT account, operation, request_digest, submission_id, blob_id, length, send_at, \
         expires_at, old_sequence, new_sequence FROM td_mta.submission_receipts \
         ORDER BY account, operation",
    ),
    (
        "submission_routes",
        "SELECT account, submission_id, submitting_profile, route_name, destination \
         FROM td_mta.submission_routes ORDER BY account, submission_id",
    ),
    (
        "submissions",
        "SELECT account, id, email_id, thread_id, identity_id, transmitted_blob_id, \
         reverse_path, send_at, expires_at, recipient_count, completed_at, notification, \
         notification_email_id, changed FROM td_mta.submissions ORDER BY account, id",
    ),
    (
        "thread_anchors",
        "SELECT account, message_id, email_id, changed FROM td_mta.thread_anchors \
         ORDER BY account, message_id COLLATE \"C\", email_id",
    ),
    (
        "threads",
        "SELECT account, id, changed FROM td_mta.threads ORDER BY account, id",
    ),
    (
        "upload_receipts",
        "SELECT account, operation, request_digest, blob_id, length, created_at, expires_at, \
         old_sequence, new_sequence FROM td_mta.upload_receipts ORDER BY account, operation",
    ),
];

/// Rows a cursor fetches at a time.
const BATCH: u32 = 512;
/// Rows at a time from a table whose rows PostgreSQL hashes from up to
/// 64 MiB of chunks or 16 MiB of text each: a fetch's work stays within
/// one statement's deadline.
const HASHED_BATCH: u32 = 16;

fn batch(table: &str) -> u32 {
    match table {
        "blobs" | "blob_search" | "config_versions" | "config_materials" => HASHED_BATCH,
        _ => BATCH,
    }
}

/// A PostgreSQL value as the td-db column of type `ty` holds it, by the
/// type alone: integers of any width, an eight-byte sequence as an
/// unsigned integer, bytes, text, a blob as its 32-byte SHA-256. `None`
/// when the value has no such reading.
fn pg_value<'r>(r: &RowRef<'r>, at: usize, ty: Type) -> Option<Value<'r>> {
    let int = || -> Option<Option<i64>> {
        match r.get::<Option<i64>>(at) {
            Err(DecodeError::Type(_)) => {}
            x => return x.ok(),
        }
        match r.get::<Option<i32>>(at) {
            Err(DecodeError::Type(_)) => {}
            x => return x.ok().map(|v| v.map(i64::from)),
        }
        r.get::<Option<i16>>(at).ok().map(|v| v.map(i64::from))
    };
    let bytes = || r.get::<Option<&[u8]>>(at).ok();
    Some(match ty {
        Type::Bool => r
            .get::<Option<bool>>(at)
            .ok()?
            .map_or(Value::Null, Value::Bool),
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => match int() {
            Some(v) => match v {
                None => Value::Null,
                Some(x) => Value::Uint(u64::try_from(x).ok()?),
            },
            None => match bytes()? {
                None => Value::Null,
                Some(b) => Value::Uint(u64::from_be_bytes(b.try_into().ok()?)),
            },
        },
        Type::I64 => int()?.map_or(Value::Null, Value::Int),
        Type::Time => int()?.map_or(Value::Null, Value::Time),
        Type::Bytes(_) | Type::VarBytes(_) => bytes()?.map_or(Value::Null, Value::Bytes),
        Type::Text(_) => r
            .get::<Option<&str>>(at)
            .ok()?
            .map_or(Value::Null, Value::Text),
        Type::Blob => match bytes()? {
            None => Value::Null,
            Some(b) => Value::Blob(b.try_into().ok()?),
        },
    })
}

/// Whether two values are one: the same kind and, but for null, equal.
fn same(a: &Value<'_>, b: &Value<'_>) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Uint(x), Value::Uint(y)) => x == y,
        (Value::Int(x), Value::Int(y)) | (Value::Time(x), Value::Time(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        (Value::Text(x), Value::Text(y)) => x == y,
        (Value::Blob(x), Value::Blob(y)) => x == y,
        _ => false,
    }
}

/// A value as a diagnostic shows it: bytes in hex, at most 64 of them.
struct Shown<'a>(&'a Value<'a>);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = |f: &mut fmt::Formatter<'_>, b: &[u8]| -> fmt::Result {
            f.write_str("x'")?;
            for x in b.iter().take(64) {
                write!(f, "{x:02x}")?;
            }
            if b.len() > 64 {
                write!(f, "..({} bytes)", b.len())?;
            }
            f.write_str("'")
        };
        match self.0 {
            Value::Null => f.write_str("null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Uint(x) => write!(f, "{x}"),
            Value::Int(x) | Value::Time(x) => write!(f, "{x}"),
            Value::Bytes(b) => hex(f, b),
            Value::Text(t) => write!(f, "{t:?}"),
            Value::Blob(b) => {
                f.write_str("blob ")?;
                hex(f, &b[..])
            }
        }
    }
}

/// A path's bytes at most, its NUL excluded (Linux's `PATH_MAX`
/// counts it).
const PATH_MAX: usize = 4095;

/// The store's export beside it, named for this process: removed when
/// dropped, but only once this run made it, so another run's file, or
/// one left by a run that died, is refused by the exporter's exclusive
/// create and never deleted.
pub(crate) struct Scratch {
    buf: [u8; PATH_MAX],
    len: usize,
    made: bool,
}

impl Scratch {
    pub(crate) fn of(store: &Path) -> Result<Self, Error> {
        let mut pid = [0u8; 32];
        let suffix = td_alloc::format_into(
            &mut pid,
            format_args!(".pg2db-compare.{}", std::process::id()),
        )
        .map_err(|_| Error::Plan("a scratch name"))?;
        let p = store.as_os_str().as_bytes();
        let mut s = Scratch {
            buf: [0; PATH_MAX],
            len: 0,
            made: false,
        };
        let end = p.len() + suffix.len();
        s.buf
            .get_mut(..p.len())
            .ok_or(Error::Argument("a --store path past PATH_MAX"))?
            .copy_from_slice(p);
        s.buf
            .get_mut(p.len()..end)
            .ok_or(Error::Argument("a --store path past PATH_MAX"))?
            .copy_from_slice(suffix.as_bytes());
        s.len = end;
        Ok(s)
    }

    pub(crate) fn path(&self) -> &Path {
        Path::new(std::ffi::OsStr::from_bytes(
            self.buf.get(..self.len).unwrap_or_default(),
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.made {
            let _ = std::fs::remove_file(self.path());
        }
    }
}

/// Compare the store at `store`, which no server serves, with the
/// PostgreSQL store `login` reaches. Counts and the first difference
/// go to `line`; a difference is [`Error::Differs`].
pub fn compare(
    login: &Login<'_>,
    store: &Path,
    memory: usize,
    line: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<Compared, Error> {
    let budget = Budget::new(memory)?;
    // PostgreSQL first: a wrong login or ledger refuses before the
    // store is copied.
    let mut src = Source::open(login, &budget)?;
    ledger::check(&mut src)?;
    let service = src.service()?;
    let mut scratch = Scratch::of(store)?;
    export_to(store, &mut scratch, line)?;
    let file = File::open(scratch.path()).map_err(|e| Error::Io("open the export", e.kind()))?;
    let mut buf = BudgetVec::filled(&budget, BODY_MAX, 0u8)?;
    let mut st = State {
        src: &mut src,
        cur: None,
        table: "",
        n: 0,
        types: [Type::Bool; TABLE_COLUMNS],
        service,
        done: Compared::default(),
        line,
        failed: None,
    };
    let r = export::read(&file, &mut buf, &mut |i| st.item(i));
    let failed = st.failed.take();
    let done = st.done;
    match (r, failed) {
        (_, Some(e)) => return Err(e),
        (Err(e), None) => return Err(Error::Export(e)),
        (Ok(_), None) => {}
    }
    if done.tables != QUERIES.len() as u64 {
        line(format_args!(
            "the store holds {} tables, td-mta-schema {}",
            done.tables,
            QUERIES.len()
        ));
        return Err(Error::Differs);
    }
    src.close()?;
    Ok(done)
}

/// Export the store to `scratch`, which this run then owns. Why the
/// exporter refused goes to `line`.
pub(crate) fn export_to(
    store: &Path,
    scratch: &mut Scratch,
    line: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<(), Error> {
    if let Err(e) = td_db_server::logical::export_store(store, scratch.path(), &mut |a| {
        line(a);
        true
    }) {
        line(format_args!("export the store: {e}"));
        return Err(match e {
            td_db_server::file::FileError::Io(what, e) => Error::Io(what, e.kind()),
            _ => Error::Io("export the store", std::io::ErrorKind::Other),
        });
    }
    scratch.made = true;
    Ok(())
}

struct State<'s, 'l> {
    src: &'s mut Source,
    cur: Option<Cursor>,
    table: &'static str,
    n: u64,
    types: [Type; TABLE_COLUMNS],
    service: bool,
    done: Compared,
    line: &'l mut dyn FnMut(fmt::Arguments<'_>),
    failed: Option<Error>,
}

/// What stops the reader: the cause is kept in `failed`.
const STOP: td_db::error::Error = td_db::error::Error::Invalid("the comparison stopped");

impl State<'_, '_> {
    fn item(&mut self, i: Item<'_>) -> Result<(), td_db::error::Error> {
        let r = match i {
            Item::Header(h) => self.header(h),
            Item::Table(t) => self.table(t),
            Item::Row(vals) => self.row(vals),
            Item::TableEnd => self.end(),
            _ => Ok(()),
        };
        r.map_err(|e| {
            self.failed = Some(e);
            STOP
        })
    }

    /// The store's schema must be td-mta-schema's, which `QUERIES`
    /// read, so that its tables' columns are the ones they yield.
    fn header(&mut self, h: &export::Header) -> Result<(), Error> {
        if h.digest != td_db::checksum::sha256(td_mta_schema::SCHEMA.as_bytes()) {
            (self.line)(format_args!(
                "the store's schema is not td-mta-schema's (version {})",
                h.version
            ));
            return Err(Error::Differs);
        }
        Ok(())
    }

    fn table(&mut self, t: &export::Table<'_>) -> Result<(), Error> {
        let (n, q) = QUERIES
            .iter()
            .find(|(n, _)| *n == t.name)
            .copied()
            .ok_or(Error::Plan("a table compare does not know"))?;
        for (d, c) in self.types.iter_mut().zip(t.columns()) {
            *d = c.ty;
        }
        self.table = n;
        self.n = 0;
        let service = n == "material_bindings" || n == "certificate_bindings";
        self.cur = if service && !self.service {
            None
        } else {
            Some(Cursor::open(self.src, q, batch(n))?)
        };
        Ok(())
    }

    fn row(&mut self, vals: &[Value<'_>]) -> Result<(), Error> {
        self.n += 1;
        let (t, n) = (self.table, self.n);
        let Some(cur) = self.cur.as_mut() else {
            (self.line)(format_args!(
                "{t}: row {n}: the store has a row the service schema lacks"
            ));
            return Err(Error::Differs);
        };
        if !cur.advance(self.src)? {
            (self.line)(format_args!(
                "{t}: row {n}: the store has more rows than PostgreSQL"
            ));
            return Err(Error::Differs);
        }
        let r = cur.row().ok_or(Error::Plan("a cursor's row"))?;
        if r.len() != vals.len() {
            return Err(Error::Plan("a compare statement of another width"));
        }
        for (j, (v, ty)) in vals.iter().zip(self.types).enumerate() {
            match pg_value(&r, j, ty) {
                Some(p) if same(v, &p) => {}
                Some(p) => {
                    (self.line)(format_args!(
                        "{t}: row {n}: column {}: the store holds {}, PostgreSQL {}",
                        j + 1,
                        Shown(v),
                        Shown(&p)
                    ));
                    return Err(Error::Differs);
                }
                None => {
                    (self.line)(format_args!(
                        "{t}: row {n}: column {}: the store holds {}, PostgreSQL another value \
                         or type",
                        j + 1,
                        Shown(v)
                    ));
                    return Err(Error::Differs);
                }
            }
        }
        self.done.rows += 1;
        if t == "mailbox_counts" {
            self.done.counters += 1;
        }
        Ok(())
    }

    fn end(&mut self) -> Result<(), Error> {
        let (t, n) = (self.table, self.n);
        if let Some(mut cur) = self.cur.take() {
            if cur.advance(self.src)? {
                (self.line)(format_args!(
                    "{t}: PostgreSQL has more rows than the store's {n}"
                ));
                return Err(Error::Differs);
            }
            cur.close(self.src)?;
        }
        self.done.tables += 1;
        (self.line)(format_args!("{t}: {n} rows the same"));
        Ok(())
    }
}
