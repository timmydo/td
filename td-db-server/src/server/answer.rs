//! What each request is answered (DESIGN.md §16, "Protocol"): the one
//! mapping from the executor's and the engine's outcomes to frames,
//! shared by the serving process and the in-memory wire tests.
//!
//! A query aborts with `Constraint`, `Budget`, `Invalid` or the
//! connection's `Handles` refusal, all at call 0, and
//! its `SchemaChanged` is that frame; a store error under a query, a
//! resolve or a group that failed whole is `Busy` (an expired snapshot
//! too), `Corrupt`, or else `Fatal`; only a transaction the engine
//! refused unrun aborts `Space` or `Invalid`, besides an upload the
//! store cannot fit in the available blocks or manifest extents
//! (`Space`, the connection's own answer).

use crate::catalog::Catalog;
use crate::exec::ExecError;
use td_db::engine::{Abort, Outcome};
use td_db::error::Error;
use td_db_client::schema::Schema;
use td_db_client::wire::{AbortReason, Answer, Calls, WireError};

fn aborted(reason: AbortReason, call: u16) -> Answer<'static> {
    Answer::Aborted { reason, call }
}

/// A snapshot found past its age or revoked. A query's or blob read's
/// on a `Begin` snapshot ends that snapshot (DESIGN.md §16).
pub const SNAPSHOT_EXPIRED: Answer<'static> = Answer::Busy("snapshot expired");

/// A store error answering a request that may not abort for it: only
/// the answers any request may take.
pub fn store_error(e: &Error) -> Answer<'_> {
    match e {
        Error::Busy(m) => Answer::Busy(m),
        Error::SnapshotExpired => SNAPSHOT_EXPIRED,
        Error::Corrupt(c) => Answer::Corrupt {
            blob: None,
            message: c.what,
        },
        Error::BlobCorrupt(d) => Answer::Corrupt {
            blob: Some((&d.id, d.chunk)),
            message: "blob chunk",
        },
        _ => Answer::Fatal("store"),
    }
}

/// A transaction the engine refused unrun: nothing applied, so its
/// `Space` and `Invalid` are definite aborts.
pub fn rejected(e: &Error) -> Answer<'_> {
    match e {
        Error::Space => aborted(AbortReason::Space, 0),
        Error::Invalid(_) => aborted(AbortReason::Invalid, 0),
        e => store_error(e),
    }
}

/// A query that failed.
pub fn query_error(e: &ExecError) -> Answer<'_> {
    match e {
        ExecError::SchemaChanged => Answer::SchemaChanged,
        ExecError::Constraint(code) => aborted(AbortReason::Constraint(*code), 0),
        ExecError::Budget(_) => aborted(AbortReason::Budget, 0),
        ExecError::Invalid(_) => aborted(AbortReason::Invalid, 0),
        ExecError::Store(e) => store_error(e),
    }
}

/// A transaction's outcome; `result` is the engine's answer buffer for
/// it.
pub fn txn<'a>(o: &'a Outcome, result: Option<&'a [u8]>) -> Answer<'a> {
    match o {
        Outcome::Committed(seq) => Answer::Committed {
            commit_seq: *seq,
            withheld: false,
            result: result.unwrap_or_default(),
        },
        Outcome::Aborted(a) => match *a {
            Abort::Constraint { call, code } => aborted(AbortReason::Constraint(code), call),
            Abort::ReadBudget { call } => aborted(AbortReason::ReadBudget, call),
            Abort::Budget { call } => aborted(AbortReason::Budget, call),
            Abort::Footprint { call } => aborted(AbortReason::Footprint, call),
            Abort::Deadline { call } => aborted(AbortReason::Deadline, call),
            Abort::SchemaChanged => Answer::SchemaChanged,
            Abort::Expired => aborted(AbortReason::Expired, 0),
            Abort::Abandoned => aborted(AbortReason::Abandoned, 0),
            Abort::Mismatch => aborted(AbortReason::Mismatch, 0),
            Abort::EpochChanged => aborted(AbortReason::EpochChanged, 0),
        },
        Outcome::Rejected(e) => rejected(e),
        Outcome::Absent | Outcome::Forgotten => Answer::Fatal("not a txn's"),
    }
}

/// A `Resolve`'s outcome; `result` the receipt's result, `None` when
/// withheld.
pub fn resolve<'a>(o: &'a Outcome, result: Option<&'a [u8]>) -> Answer<'a> {
    match o {
        Outcome::Committed(seq) => Answer::Committed {
            commit_seq: *seq,
            withheld: result.is_none(),
            result: result.unwrap_or_default(),
        },
        Outcome::Aborted(Abort::Abandoned) => aborted(AbortReason::Abandoned, 0),
        Outcome::Aborted(Abort::Mismatch) => aborted(AbortReason::Mismatch, 0),
        Outcome::Absent => Answer::Absent,
        Outcome::Forgotten => Answer::Forgotten,
        Outcome::Rejected(e) => store_error(e),
        Outcome::Aborted(_) => Answer::Fatal("not a resolve's"),
    }
}

/// Whether schema role `role` holds statement `statement`.
pub fn grants(s: &Schema<'_>, role: u8, statement: u16) -> bool {
    s.statements()
        .get(usize::from(statement))
        .is_some_and(|st| u32::from(st.roles) & (1u32 << u32::from(role)) != 0)
}

/// Whether schema role `role` holds every statement a receipt lists by
/// persistent id.
pub fn holds(s: &Schema<'_>, cat: &Catalog, role: u8, ids: &[u32]) -> bool {
    ids.iter().all(|id| {
        cat.statements()
            .iter()
            .position(|x| x == id)
            .and_then(|i| u16::try_from(i).ok())
            .is_some_and(|i| grants(s, role, i))
    })
}

/// The canonical request bytes a receipt's digest covers, into `out`:
/// each call's persistent statement id and its arguments' length and
/// bytes as sent, all big endian; the ids into `ids`. Their lengths.
pub fn canonical(
    cat: &Catalog,
    calls: &Calls<'_>,
    out: &mut [u8],
    ids: &mut [u32],
) -> Result<(usize, usize), WireError> {
    let mut at = 0usize;
    let mut n = 0usize;
    for c in calls.iter() {
        let id = *cat
            .statements()
            .get(usize::from(c.statement))
            .ok_or(WireError::Statement)?;
        *ids.get_mut(n).ok_or(WireError::Space)? = id;
        n += 1;
        let bytes = c.args.bytes();
        let len = u32::try_from(bytes.len()).map_err(|_| WireError::Space)?;
        for part in [&id.to_be_bytes()[..], &len.to_be_bytes()[..], bytes] {
            let end = at.checked_add(part.len()).ok_or(WireError::Space)?;
            out.get_mut(at..end)
                .ok_or(WireError::Space)?
                .copy_from_slice(part);
            at = end;
        }
    }
    Ok((at, n))
}

/// The notify channels of a transaction's calls, by declaration index.
pub fn notified(s: &Schema<'_>, calls: &Calls<'_>) -> u64 {
    calls
        .iter()
        .filter_map(|c| s.statements().get(usize::from(c.statement)))
        .fold(0, |m, st| m | st.notify)
}
