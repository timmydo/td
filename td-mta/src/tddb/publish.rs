//! The end of a service's transaction: how long it may be tried, why it
//! was refused, and what became of one whose answer was lost.
use super::service::{client_error, Service};
use crate::ports::Error;
use std::time::{Duration, Instant};
use td_crypto::SystemEntropy;
use td_db_client::{
    client::Resolved,
    wire::{AbortReason, BLOB_DATA_MAX, UPLOAD_TIMEOUT_MAX_MS},
    Transport,
};
use td_mta_schema::{
    abort,
    write::{Attempt, Failure as Refused, Pending, Writer},
};

/// How long to leave a busy store alone.
const PAUSE: Duration = Duration::from_millis(3);

/// Why an attempt stored nothing, as far as is known.
pub(super) enum Stop {
    /// It certainly stored nothing, and may be made again.
    Again,
    /// It may have stored everything, and the store does not say.
    Unknown,
    /// It certainly stored nothing.
    Refused(Error),
}
impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Refused(error)
    }
}
impl From<td_alloc::Error> for Stop {
    fn from(_: td_alloc::Error) -> Self {
        Self::Refused(Error::Capacity)
    }
}

/// The milliseconds left until `job`.
fn left(job: Instant) -> u32 {
    let left = job.saturating_duration_since(Instant::now());
    u32::try_from(left.as_millis()).unwrap_or(u32::MAX)
}

/// Send `bytes`, whose digest is `digest`, for a transaction of this
/// connection to store. `before` is asked before each part of them.
pub(super) fn upload<T: Transport>(
    db: &mut Writer<'_, T>,
    (bytes, digest): (&[u8], &[u8; 32]),
    job: Instant,
    mut before: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<[u8; 32], Error> {
    let timeout = left(job).clamp(1, UPLOAD_TIMEOUT_MAX_MS);
    db.blob_begin(bytes.len() as u64, digest, timeout)
        .map_err(client_error)?;
    for part in bytes.chunks(BLOB_DATA_MAX) {
        before(part)?;
        db.blob_data(part).map_err(client_error)?;
    }
    db.blob_end().map_err(client_error)
}

/// Let a transaction be tried until `job`.
pub(super) fn until(job: Instant) -> impl FnMut(Attempt) -> u32 {
    move |attempt| {
        if attempt == Attempt::Busy {
            std::thread::sleep(PAUSE);
        }
        left(job)
    }
}

impl Service<'_> {
    /// Ask the store what became of a transaction whose answer was lost.
    /// It was committed if this succeeds.
    pub(super) fn settle(
        &self,
        pending: &Pending,
        job: Instant,
        entropy: &mut SystemEntropy,
    ) -> Result<(), Stop> {
        while Instant::now() < job {
            if let Ok(mut db) = self.connect(pending.role(), job, entropy) {
                match db.resolve(pending) {
                    Some(Resolved::Committed { .. }) => return Ok(()),
                    Some(Resolved::Absent | Resolved::Aborted(AbortReason::Abandoned)) => {
                        return Err(Stop::Again)
                    }
                    Some(Resolved::Refused(_) | Resolved::Lost(_)) => {}
                    Some(Resolved::Aborted(_) | Resolved::Forgotten) | None => break,
                }
            }
            std::thread::sleep(PAUSE);
        }
        Err(Stop::Unknown)
    }
}

pub(super) fn refusal(error: Refused) -> Error {
    match error {
        Refused::Client(error) => client_error(error),
        Refused::Stopped => Error::Deadline,
        Refused::Aborted { reason, .. } => match reason {
            AbortReason::Constraint(abort::QUOTA) => Error::Quota,
            AbortReason::Constraint(abort::POLICY | abort::UNAUTHENTICATED) => Error::Forbidden,
            AbortReason::Constraint(abort::CONFLICT | abort::EPOCH) => Error::Conflict,
            AbortReason::Constraint(abort::CAPACITY) | AbortReason::Space => Error::Capacity,
            AbortReason::Constraint(_) => Error::Corrupt,
            AbortReason::Deadline => Error::Deadline,
            _ => Error::Busy,
        },
        Refused::Exhausted | Refused::Unknown { .. } => Error::Busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_transaction_says_whose_fault_it_was() {
        let abort = |code| {
            refusal(Refused::Aborted {
                reason: AbortReason::Constraint(code),
                call: 0,
            })
        };
        assert_eq!(abort(abort::QUOTA), Error::Quota);
        assert_eq!(abort(abort::POLICY), Error::Forbidden);
        assert_eq!(abort(abort::UNAUTHENTICATED), Error::Forbidden);
        assert_eq!(abort(abort::CAPACITY), Error::Capacity);
        assert_eq!(abort(abort::CONFLICT), Error::Conflict);
        assert_eq!(abort(abort::EPOCH), Error::Conflict);
        assert_eq!(abort(u16::MAX), Error::Corrupt);
        assert_eq!(refusal(Refused::Stopped), Error::Deadline);
        assert_eq!(refusal(Refused::Exhausted), Error::Busy);
    }
}
