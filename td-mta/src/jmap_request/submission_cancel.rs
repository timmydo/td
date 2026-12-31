//! One whole-submission cancellation with response capacity before effects.
use super::{submission_set::states, Error, SubmissionAccess, Worker};
use crate::{
    admission::work::Meter,
    bounded::TextBuffer,
    format::Sequence,
    ids::{AccountId, DeviceId, StoreEpoch, SubmissionId},
    ports::{self, Deadline},
    submission_request,
    sync::DataState,
    wire,
};
use std::ops::Range;
use td_json::arena::Value;

/// The message to take back, and at which state of the account.
pub struct CancelRequest {
    pub account: AccountId,
    pub device: DeviceId,
    pub submission: SubmissionId,
    pub expected: Option<(StoreEpoch, u64)>,
    pub deadline: Deadline,
}

/// Why a message was not taken back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelError {
    /// `Conflict` if the account changed.
    Store(ports::Error),
    /// It may have been: the answer to the commit is lost.
    Indeterminate,
    Missing,
    /// Somebody may have received it.
    CannotUnsend,
}
impl From<ports::Error> for CancelError {
    fn from(error: ports::Error) -> Self {
        Self::Store(error)
    }
}

/// What a canceled submission reports to the client, for all its recipients.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubmissionCanceled {
    pub submission: SubmissionId,
    pub recipients: u32,
    pub changed: u32,
    pub old_sequence: u64,
    pub new_sequence: u64,
}

/// Trusted adapter to the store. A cancellation whose outcome is unknown must
/// be retained, and refuse the next one, until it is settled.
pub trait SubmissionCanceler {
    fn cancel(
        &self,
        input: CancelRequest,
        meter: &mut Meter,
    ) -> Result<SubmissionCanceled, CancelError>;
}
impl Worker<'_, '_, '_, '_, '_> {
    pub(super) fn submission_cancel(
        &mut self,
        access: SubmissionAccess<'_>,
        update: Value<'_>,
        expected: Option<(StoreEpoch, u64)>,
        maximum: usize,
    ) -> Result<Range<u64>, Error> {
        let canceler = access.canceler.ok_or(Error::InvalidArguments)?;
        if expected.is_some_and(|(epoch, sequence)| {
            epoch != access.state.epoch || sequence != access.state.sequence.number()
        }) {
            return Err(Error::StateMismatch);
        }
        let mut objects = update.as_object().ok_or(Error::InvalidArguments)?;
        if objects.len() > maximum {
            return Err(Error::RequestTooLarge);
        }
        if objects.len() != 1 {
            return Err(Error::InvalidArguments);
        }
        let (key, value) = objects.next_bytes().ok_or(Error::InvalidArguments)?;
        let key = std::str::from_utf8(key).map_err(|_| Error::InvalidArguments)?;
        let id = wire::Id::parse(key).map_err(|_| Error::InvalidArguments)?;
        let patch = self
            .retention
            .with_mutation_meter(self.execution, |meter| {
                Ok(submission_request::cancellation(
                    value,
                    access.clock,
                    self.execution,
                    meter,
                ))
            })
            .map_err(|error| super::email_set::failure(error, expected.is_some(), 1))?;
        let refusal = match patch {
            Ok(()) => None,
            Err(submission_request::Error::Property(_)) => Some("invalidProperties"),
            Err(submission_request::Error::Capacity) => return Err(Error::StorageCapacity),
            Err(submission_request::Error::Deadline) => return Err(Error::ExecutionDeadline),
            Err(submission_request::Error::Clock) => return Err(Error::State),
        };
        let submission = id.local();
        let refusal = refusal.or(if submission.is_none() {
            Some("notFound")
        } else {
            None
        });
        let bound = 2048usize
            .checked_add(key.len())
            .ok_or(Error::ResponseCapacity)?;
        if bound as u64 > self.available()? {
            return Err(Error::ResponseCapacity);
        }
        let mut bytes = td_alloc::Buffer::filled(self.budget, bound, 0u8)
            .map_err(|_| Error::ResponseCapacity)?;
        let reserved = self
            .retention
            .reserve_mutation_output(bound)
            .map_err(Error::Storage)?;
        let mut old = access.state;
        let mut new = old;
        let refusal = if let Some(reason) = refusal {
            Some(reason)
        } else {
            let submission = submission.ok_or(Error::State)?;
            let result = self
                .retention
                .with_mutation_meter(self.execution, |meter| {
                    Ok(canceler.cancel(
                        CancelRequest {
                            account: self.account,
                            device: access.device,
                            submission,
                            expected,
                            deadline: self.execution,
                        },
                        meter,
                    ))
                })
                .map_err(|error| super::email_set::failure(error, expected.is_some(), 1))?;
            match result {
                Ok(outcome) => {
                    if outcome.submission != submission
                        || !(1..=1000).contains(&outcome.recipients)
                        || !(outcome.changed == 0 || outcome.changed == outcome.recipients)
                        || outcome.old_sequence == 0
                        || expected.is_some_and(|(_, sequence)| sequence != outcome.old_sequence)
                        || (if outcome.changed == 0 {
                            Some(outcome.old_sequence)
                        } else {
                            outcome.old_sequence.checked_add(1)
                        }) != Some(outcome.new_sequence)
                    {
                        return Err(Error::ServerPartialFail);
                    }
                    old = DataState {
                        sequence: Sequence::from_u64(outcome.old_sequence),
                        ..old
                    };
                    new = DataState {
                        sequence: Sequence::from_u64(outcome.new_sequence),
                        ..old
                    };
                    None
                }
                Err(error) => Some(classify(error, expected.is_some())?),
            }
        };
        let mut output = TextBuffer::new(&mut bytes);
        states(&mut output, old, new)?;
        output
            .append(",\"created\":null,\"notCreated\":null,")
            .map_err(|_| Error::ServerPartialFail)?;
        if let Some(kind) = refusal {
            output
                .format(format_args!(
                    "\"updated\":null,\"notUpdated\":{{\"{key}\":{{\"type\":\"{kind}\"}}}}"
                ))
                .map_err(|_| Error::ServerPartialFail)?;
        } else {
            output
                .format(format_args!(
                    "\"updated\":{{\"{key}\":null}},\"notUpdated\":null"
                ))
                .map_err(|_| Error::ServerPartialFail)?;
        }
        output
            .append(",\"destroyed\":null,\"notDestroyed\":null}")
            .map_err(|_| Error::ServerPartialFail)?;
        let length = output.len();
        self.retention
            .finish_mutation_output(
                reserved,
                bytes.get(..length).ok_or(Error::ServerPartialFail)?,
            )
            .map_err(Error::Storage)
    }
}
fn classify(error: CancelError, conditional: bool) -> Result<&'static str, Error> {
    match error {
        CancelError::Missing => Ok("notFound"),
        CancelError::CannotUnsend => Ok("cannotUnsend"),
        CancelError::Store(ports::Error::Forbidden) => Ok("forbidden"),
        CancelError::Indeterminate => Err(Error::ServerPartialFail),
        CancelError::Store(ports::Error::Conflict) if conditional => Err(Error::StateMismatch),
        CancelError::Store(ports::Error::Deadline) => Err(Error::ExecutionDeadline),
        CancelError::Store(ports::Error::Capacity) => Err(Error::StorageCapacity),
        CancelError::Store(ports::Error::Corrupt) => Err(Error::Storage(ports::Error::Corrupt)),
        CancelError::Store(_) => Err(Error::StorageBusy),
    }
}
