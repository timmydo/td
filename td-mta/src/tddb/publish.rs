//! The end of a service's transaction: how long it may be tried, why it
//! was refused, and what became of one whose answer was lost.
use super::{
    service::{aborted, client_error, transient, Store},
    socket::STEP,
};
use crate::ports::Error;
use std::time::{Duration, Instant};
use td_crypto::{Crypto, Digest, Provider, SystemEntropy};
use td_db_client::{
    client::{self, Refusal, Resolved},
    wire::{AbortReason, BLOB_DATA_MAX, UPLOAD_TIMEOUT_MAX_MS},
    Transport,
};
use td_mta_schema::write::{Attempt, Failure as Refused, Pending, Writer};

/// How long to leave a busy store alone.
const PAUSE: Duration = Duration::from_millis(3);
/// The same after having asked it many times.
const PAUSE_MAX: Duration = Duration::from_millis(250);

/// How long an upload waits for the store to grow, but no more than half of
/// its job's time. A growth takes a few seconds; a sender told to come back
/// takes minutes.
const ROOM: Duration = Duration::from_secs(20);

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

/// Bytes for a transaction to store.
#[derive(Clone, Copy)]
pub(super) struct Content<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) digest: [u8; 32],
}
impl<'a> Content<'a> {
    pub(super) fn of(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut hash = Provider.sha256()?;
        hash.update(bytes)?;
        Ok(Self {
            bytes,
            digest: hash.finish()?,
        })
    }
}

/// The milliseconds left until `job`.
fn left(job: Instant) -> u32 {
    let left = job.saturating_duration_since(Instant::now());
    u32::try_from(left.as_millis()).unwrap_or(u32::MAX)
}

/// Leave a busy store alone for `pause`, longer each time, and say whether
/// there is time left to ask it again.
fn wait(pause: &mut Duration, job: Instant) -> bool {
    std::thread::sleep((*pause).min(job.saturating_duration_since(Instant::now())));
    *pause = PAUSE_MAX.min(*pause * 2);
    Instant::now() < job
}

/// Send `bytes`, whose digest is `digest`, for a transaction of this
/// connection to store. `before` is asked before each part of them.
///
/// The store refuses an upload as busy while a commit or other uploads hold
/// the room for it, or the role has as many as it may. That passes, so this
/// asks again until `job`. One that has no room at all grows, which it gets
/// [`ROOM`] for. A connection that keeps one it has not used yet calls
/// [`upload_second`].
pub(super) fn upload<T: Transport>(
    db: &mut Writer<'_, T>,
    content: (&[u8], &[u8; 32]),
    job: Instant,
    before: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<[u8; 32], Error> {
    upload_until(db, content, job, job, before)
}

/// [`upload`] beside another one that this connection keeps. Several that do
/// so may each wait for what the others keep, so this asks only for the time
/// of one step.
pub(super) fn upload_second<T: Transport>(
    db: &mut Writer<'_, T>,
    content: (&[u8], &[u8; 32]),
    job: Instant,
    before: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<[u8; 32], Error> {
    let now = Instant::now();
    let busy = now.checked_add(STEP).map_or(job, |end| end.min(job));
    upload_until(db, content, job, busy, before)
}

fn upload_until<T: Transport>(
    db: &mut Writer<'_, T>,
    (bytes, digest): (&[u8], &[u8; 32]),
    job: Instant,
    busy: Instant,
    mut before: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<[u8; 32], Error> {
    let mut pause = PAUSE;
    let now = Instant::now();
    let room = ROOM.min(job.saturating_duration_since(now) / 2);
    let room = now.checked_add(room).map_or(busy, |end| end.min(busy));
    loop {
        let timeout = left(job).clamp(1, UPLOAD_TIMEOUT_MAX_MS);
        match db.blob_begin(bytes.len() as u64, digest, timeout) {
            Ok(()) => break,
            Err(client::Error::Refused(Refusal::Busy)) if wait(&mut pause, busy) => {}
            Err(client::Error::Aborted(AbortReason::Space)) if wait(&mut pause, room) => {}
            Err(error) => return Err(client_error(error)),
        }
    }
    for part in bytes.chunks(BLOB_DATA_MAX) {
        before(part)?;
        db.blob_data(part).map_err(client_error)?;
    }
    db.blob_end().map_err(client_error)
}

/// Whether the store may answer another time.
fn passes(error: client::Error) -> bool {
    transient(client_error(error))
}

/// How long the store may work on a transaction. It ends sooner than the
/// wait for its answer, which then says what became of it.
const WORK_MS: u32 = 9_000;
const _: () = assert!((WORK_MS as u128) < STEP.as_millis());

/// How long to ask what became of a transaction, where the wait for its
/// answer may have been the whole job.
pub(super) const SETTLE: Duration = Duration::from_secs(10);

/// Let a transaction be tried until `job`.
pub(super) fn until(job: Instant) -> impl FnMut(Attempt) -> u32 {
    move |attempt| {
        if attempt == Attempt::Busy {
            std::thread::sleep(PAUSE);
        }
        left(job).min(WORK_MS)
    }
}

impl Store<'_> {
    /// Ask the store what became of a transaction whose answer was lost.
    /// It was committed if this succeeds.
    pub(super) fn settle(
        &self,
        pending: &Pending,
        job: Instant,
        entropy: &mut SystemEntropy,
    ) -> Result<(), Stop> {
        let mut pause = PAUSE;
        let mut wait = || wait(&mut pause, job);
        loop {
            match self.connect(pending.role(), job, entropy) {
                Ok(mut db) => loop {
                    match db.resolve(pending) {
                        Some(Resolved::Committed { .. }) => return Ok(()),
                        Some(Resolved::Absent | Resolved::Aborted(AbortReason::Abandoned)) => {
                            return Err(Stop::Again)
                        }
                        // The connection serves for asking again.
                        Some(Resolved::Refused(Refusal::Busy)) if wait() => {}
                        Some(Resolved::Refused(refusal))
                            if passes(client::Error::Refused(refusal)) =>
                        {
                            break
                        }
                        Some(Resolved::Lost(error)) if passes(error) => break,
                        _ => return Err(Stop::Unknown),
                    }
                },
                Err(error) if transient(error) => {}
                Err(_) => return Err(Stop::Unknown),
            }
            if !wait() {
                return Err(Stop::Unknown);
            }
        }
    }
}

pub(super) fn refusal(error: Refused) -> Error {
    match error {
        Refused::Client(error) => client_error(error),
        Refused::Stopped => Error::Deadline,
        Refused::Aborted { reason, .. } => aborted(reason),
        Refused::Exhausted | Refused::Unknown { .. } => Error::Busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_db_client::{wire::WireError, TransportError};
    use td_mta_schema::abort;

    /// Every reason the store has. A new one does not compile until
    /// `aborted` says what it means.
    #[test]
    fn every_refusal_of_the_store_says_what_can_be_done() {
        use client::Error as E;
        for (reason, expected) in [
            (AbortReason::Constraint(abort::QUOTA), Error::Quota),
            (AbortReason::Constraint(abort::MISSING), Error::NotFound),
            (AbortReason::Constraint(abort::POLICY), Error::Forbidden),
            (
                AbortReason::Constraint(abort::UNAUTHENTICATED),
                Error::Forbidden,
            ),
            (AbortReason::Constraint(abort::CAPACITY), Error::Capacity),
            (AbortReason::Constraint(abort::CONFLICT), Error::Conflict),
            (AbortReason::Constraint(abort::EPOCH), Error::Conflict),
            (AbortReason::Constraint(0), Error::Corrupt),
            (AbortReason::Constraint(u16::MAX), Error::Corrupt),
            (AbortReason::Budget, Error::Capacity),
            (AbortReason::Deadline, Error::Deadline),
            (AbortReason::Space, Error::Busy),
            (AbortReason::Invalid, Error::Busy),
            (AbortReason::Expired, Error::Busy),
            (AbortReason::Abandoned, Error::Busy),
            (AbortReason::Mismatch, Error::Busy),
            (AbortReason::EpochChanged, Error::Conflict),
            (AbortReason::Footprint, Error::Capacity),
            (AbortReason::Handles, Error::Capacity),
            (AbortReason::ReadBudget, Error::Busy),
        ] {
            let transaction = refusal(Refused::Aborted { reason, call: 0 });
            assert_eq!(transaction, expected, "{reason:?}");
            assert_eq!(client_error(E::Aborted(reason)), expected, "{reason:?}");
        }
        for (refused, expected) in [
            (Refusal::Busy, Error::Busy),
            (Refusal::Deadline, Error::Deadline),
            (Refusal::Denied, Error::Corrupt),
            (Refusal::TooLarge, Error::Capacity),
            (Refusal::Corrupt { blob: None }, Error::Corrupt),
            (Refusal::Fatal, Error::Busy),
            (Refusal::SchemaChanged, Error::Schema),
            (Refusal::Barrier, Error::Busy),
        ] {
            assert_eq!(client_error(E::Refused(refused)), expected, "{refused:?}");
        }
        for (error, expected) in [
            (E::Send(TransportError::TimedOut), Error::Deadline),
            (E::Receive(TransportError::TimedOut), Error::Deadline),
            (E::Send(TransportError::Closed), Error::Busy),
            (E::Receive(TransportError::Closed), Error::Busy),
            (E::Closed, Error::Busy),
            (E::Request(WireError::Space), Error::Capacity),
            (E::Request(WireError::Range("calls")), Error::Capacity),
            (E::Request(WireError::TooLong), Error::Capacity),
            (E::Request(WireError::Value("a value")), Error::Invalid),
        ] {
            assert_eq!(client_error(error), expected, "{error:?}");
            assert_eq!(refusal(Refused::Client(error)), expected, "{error:?}");
        }
        assert_eq!(refusal(Refused::Stopped), Error::Deadline);
        assert_eq!(refusal(Refused::Exhausted), Error::Busy);
    }
}
