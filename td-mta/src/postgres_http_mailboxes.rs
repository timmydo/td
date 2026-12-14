//! Bounded folder creation and deletion for the fixed HTTPS body worker.
use crate::{
    admission::work::{Charge, Meter, Stop},
    clock::RuntimeClock,
    device_credentials::Presented,
    format::Sequence,
    ids::{AccountId, DeviceId, MailboxId, MailboxOperationId, StoreEpoch},
    jmap_request::dispatch::MailboxMutator,
    ports::{Clock, CommitFailure, Deadline, Error},
    postgres_input::Loaded,
    postgres_mailbox_set::{self as changes, Change},
    postgres_probe,
    postgres_read::ReadSlots,
    postgres_runtime_profile::Binding,
    postgres_settlement::{self as settlement, Retained},
    store_fs::{
        MailboxCreateCompletion, MailboxCreateRequest, MailboxCreateResult,
        MailboxDeleteCompletion, MailboxDeleteRequest, MailboxDeleteResult, UploadError,
    },
};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
/// One active or uncertain mutation and the socket it was published to.
/// Retain this owner across HTTP requests.
/// Production startup/recovery wiring remains part of the backend cutover.
#[derive(Default)]
pub struct Pending {
    change: Mutex<Option<Retained<Change>>>,
}
impl Pending {
    pub fn operation(&self) -> Result<Option<MailboxOperationId>, Error> {
        Ok(self
            .change
            .try_lock()
            .map_err(|_| Error::Busy)?
            .as_ref()
            .map(|held| held.change.operation()))
    }
}

/// A confirmed historical receipt; settling never authorizes a fresh write.
#[derive(Debug)]
pub struct Settled {
    pub operation: MailboxOperationId,
    pub outcome: changes::Outcome,
}
impl Pending {
    /// Use a separate settlement connection allowance, never foreground slots.
    /// A found receipt or proven absence releases the operation; any error
    /// retains it for historical inspection.
    pub fn settle(
        &self,
        loaded: &Loaded,
        settlement_slots: &ReadSlots,
        clock: &RuntimeClock,
        until: Deadline,
    ) -> Result<Option<Settled>, Error> {
        let mut pending = self.change.try_lock().map_err(|_| Error::Busy)?;
        if pending.is_none() {
            return Ok(None);
        }
        let now = Instant::now();
        let deadline = clock.deadline_instant(until)?.min(
            now.checked_add(Duration::from_secs(10))
                .ok_or(Error::Invalid)?,
        );
        if now >= deadline {
            return Err(Error::Deadline);
        }
        settle_held(&mut pending, loaded, settlement_slots, deadline)
    }
}
/// Inspect only at the retained socket. Absence proves rollback unless another
/// process swept the expired receipt (POSTGRES.md section 165).
fn settle_held(
    pending: &mut Option<Retained<Change>>,
    loaded: &Loaded,
    slots: &ReadSlots,
    deadline: Instant,
) -> Result<Option<Settled>, Error> {
    let Some(held) = pending.as_ref() else {
        return Ok(None);
    };
    let _slot = slots.acquire().map_err(|_| Error::Busy)?;
    let connection = settlement::request(loaded);
    let settled = changes::inspect(&connection, deadline, &held.change)
        .map_err(map_error)?
        .map(|outcome| Settled {
            operation: held.change.operation(),
            outcome,
        });
    *pending = None;
    Ok(settled)
}

/// Borrows the request secret only during bounded synchronous publication.
pub struct Mailboxes<'a> {
    pub loaded: &'a Loaded,
    pub binding: &'a Binding,
    pub slots: &'a ReadSlots,
    pub clock: &'a RuntimeClock,
    pub pending: &'a Pending,
    pub password: &'a [u8],
}

fn creation_result(entry: changes::ResultEntry) -> Result<MailboxCreateResult, Error> {
    match entry {
        changes::ResultEntry::Created(id) => Ok(MailboxCreateResult::Created(id)),
        changes::ResultEntry::InvalidName => Ok(MailboxCreateResult::InvalidName),
        changes::ResultEntry::OverQuota => Ok(MailboxCreateResult::OverQuota),
        changes::ResultEntry::AlreadyExists => Ok(MailboxCreateResult::AlreadyExists),
        _ => Err(Error::Corrupt),
    }
}

impl MailboxMutator for Mailboxes<'_> {
    fn create_mailboxes(
        &self,
        request: MailboxCreateRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxCreateCompletion, UploadError> {
        if request.names.len() > changes::MAX_CREATES {
            return Err(Error::Capacity.into());
        }
        let mut results = Vec::new();
        results
            .try_reserve_exact(request.names.len())
            .map_err(|_| Error::Capacity)?;
        let complete = self.apply(
            Request {
                account: request.account,
                device: request.device,
                expected: request.expected,
                deadline: request.deadline,
                names: Some(request.names),
                mailbox: None,
            },
            meter,
        )?;
        for result in complete.results {
            results.push(creation_result(result)?);
        }
        Ok(MailboxCreateCompletion {
            before_epoch: complete.before_epoch,
            before_sequence: complete.before_sequence,
            outcome: complete.outcome,
            results,
            admission_stopped: complete.admission_stopped,
        })
    }
    fn delete_mailbox(
        &self,
        request: MailboxDeleteRequest,
        meter: &mut Meter,
    ) -> Result<MailboxDeleteCompletion, UploadError> {
        let complete = self.apply(
            Request {
                account: request.account,
                device: request.device,
                expected: request.expected,
                deadline: request.deadline,
                names: None,
                mailbox: request.mailbox,
            },
            meter,
        )?;
        let result = complete
            .results
            .first()
            .map(|result| match result {
                changes::ResultEntry::Destroyed(id) if Some(*id) == request.mailbox => {
                    Ok(MailboxDeleteResult::Destroyed)
                }
                changes::ResultEntry::NotFound => Ok(MailboxDeleteResult::NotFound),
                changes::ResultEntry::Forbidden => Ok(MailboxDeleteResult::Forbidden),
                changes::ResultEntry::HasChild => Ok(MailboxDeleteResult::HasChild),
                changes::ResultEntry::HasEmail => Ok(MailboxDeleteResult::HasEmail),
                _ => Err(Error::Corrupt),
            })
            .transpose()?;
        Ok(MailboxDeleteCompletion {
            before_epoch: complete.before_epoch,
            before_sequence: complete.before_sequence,
            outcome: complete.outcome,
            result,
            admission_stopped: complete.admission_stopped,
        })
    }
}
struct Request<'a> {
    account: AccountId,
    device: DeviceId,
    expected: Option<(StoreEpoch, Sequence)>,
    deadline: Deadline,
    names: Option<&'a [&'a str]>,
    mailbox: Option<MailboxId>,
}
struct Completion {
    before_epoch: StoreEpoch,
    before_sequence: Sequence,
    outcome: Result<Sequence, CommitFailure>,
    results: Vec<changes::ResultEntry>,
    admission_stopped: bool,
}
impl Mailboxes<'_> {
    fn apply(&self, request: Request<'_>, meter: &mut Meter) -> Result<Completion, Error> {
        if !self.binding.roles().jmap()
            || self.loaded.bootstrap.profile() != self.binding.profile()
            || request.account != self.binding.account()
            || Presented::parse(self.password).is_none_or(|value| value.id() != request.device)
        {
            return Err(Error::Forbidden);
        }
        if request
            .expected
            .is_some_and(|(epoch, _)| epoch != self.binding.epoch())
        {
            return Err(Error::Conflict);
        }
        let count = request.names.map_or(1, <[&str]>::len);
        if count > changes::MAX_CREATES || meter.deadline() < request.deadline.into() {
            return Err(Error::Capacity);
        }
        let now = self.clock.sample()?.monotonic;
        let until = Deadline::after(now, 10_000)?.min(request.deadline);
        meter
            .charge(
                now,
                Charge {
                    records: count as u64
                        * (crate::postgres_mailboxes::MAX_MAILBOXES as u64
                            + changes::MAX_CREATES as u64
                            + 32)
                        + 32,
                    ..Default::default()
                },
            )
            .map_err(|error| match error {
                Stop::Deadline => Error::Deadline,
                _ => Error::Capacity,
            })?;
        let deadline = self.clock.deadline_instant(until)?;
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let mut pending = self.pending.change.try_lock().map_err(|_| Error::Busy)?;
        if Retained::inspect_before_write(&mut pending, self.binding.account(), Instant::now()) {
            // Settle within this request's capped deadline, with a foreground
            // slot it releases before taking its own.
            settlement::charge(meter, self.clock, 1)?;
            let inline = settlement::inline_deadline(deadline)?;
            if settle_held(&mut pending, self.loaded, self.slots, inline).is_err()
                || pending.is_some()
            {
                return Err(Error::Busy);
            }
        }
        let _slot = self.slots.acquire().map_err(|_| Error::Busy)?;
        let mut results = Vec::new();
        results
            .try_reserve_exact(count)
            .map_err(|_| Error::Capacity)?;
        let change = match request.names {
            Some(names) => changes::prepare_with_meter(
                self.binding,
                request.device,
                request.expected.map(|(_, sequence)| sequence.number()),
                names,
                deadline,
                meter,
                self.clock,
            ),
            None => changes::prepare_delete_with_meter(
                self.binding,
                request.device,
                request.expected.map(|(_, sequence)| sequence.number()),
                request.mailbox,
                deadline,
                meter,
                self.clock,
            ),
        }
        .map_err(map_error)?;
        let connection = settlement::request(self.loaded);
        match changes::publish(&connection, deadline, &change, self.password) {
            Ok(outcome) => {
                if outcome.results.len() != count {
                    *pending = Some(Retained::new(change, self.binding.account()));
                    return Err(Error::Corrupt);
                }
                results.extend(outcome.results);
                Ok(Completion {
                    before_epoch: self.binding.epoch(),
                    before_sequence: Sequence::from_u64(outcome.old_sequence),
                    outcome: Ok(Sequence::from_u64(outcome.new_sequence)),
                    results,
                    admission_stopped: false,
                })
            }
            Err(changes::Error::Indeterminate) => {
                *pending = Some(Retained::new(change, self.binding.account()));
                Ok(Completion {
                    before_epoch: self.binding.epoch(),
                    before_sequence: Sequence::from_u64(0),
                    outcome: Err(CommitFailure::Indeterminate(Error::WriterStopped)),
                    results,
                    admission_stopped: true,
                })
            }
            Err(error) => Err(map_error(error)),
        }
    }
}
fn map_error(error: changes::Error) -> Error {
    match error {
        changes::Error::Connection(postgres_probe::Error::Deadline) => Error::Deadline,
        changes::Error::Unauthenticated | changes::Error::Policy => Error::Forbidden,
        changes::Error::State | changes::Error::Epoch => Error::Conflict,
        changes::Error::Capacity => Error::Capacity,
        changes::Error::Integrity => Error::Corrupt,
        changes::Error::Validation(error) => error,
        _ => Error::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_preserves_quota_and_name_errors() {
        use changes::ResultEntry as Entry;
        for (entry, want) in [
            (Entry::OverQuota, MailboxCreateResult::OverQuota),
            (Entry::InvalidName, MailboxCreateResult::InvalidName),
            (Entry::AlreadyExists, MailboxCreateResult::AlreadyExists),
        ] {
            assert_eq!(creation_result(entry), Ok(want));
        }
        assert!(matches!(
            creation_result(Entry::NotFound),
            Err(Error::Corrupt)
        ));
    }
}
