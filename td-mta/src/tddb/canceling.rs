//! Taking back a message that nobody can have received yet.
use super::{
    change::{Calls, Changes, Id, Plan},
    service::{sequence_within, uint},
    RoleSocket,
};
use crate::{
    admission::work::Meter,
    format::{row::MAX_RECIPIENTS, Sequence},
    jmap_request::dispatch::{SubmissionCanceled, SubmissionCanceler},
    ports::{CommitFailure, Error},
    storage::{http_cancellations as canceling, submission_cancel as refusals},
};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, rows, singleton},
    write::Writer,
};

/// The most recipients one call cancels.
const CALL: u32 = 256;
/// A recipient's states and the phase in which a smart host may have taken
/// the message (QUEUE.md, "Recipient state invariants").
const ACCEPTED: u64 = 4;
const CANCELED: u64 = 6;
const POSSIBLE: u64 = 3;

enum Verdict {
    Missing,
    Sent,
    /// Cancel all recipients, or none if all are canceled already.
    Cancel(bool),
}

struct Cancellation {
    submission: Id,
    recipients: u32,
    verdict: Verdict,
}

impl Plan for Cancellation {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if !matches!(self.verdict, Verdict::Cancel(true)) {
            return Ok(());
        }
        let submission = Value::Bytes(&self.submission);
        // The relay finds out about an attempt it has begun when it next asks.
        calls.add("submission_cancel", &[submission, Value::Bool(true)])?;
        for first in (0..self.recipients).step_by(CALL as usize) {
            let first = Value::Uint(first.into());
            calls.add("recipients_cancel", &[submission, first])?;
        }
        Ok(())
    }
}

fn refused(error: Error) -> canceling::Error {
    match error {
        Error::Conflict => canceling::Error::Publication(refusals::Error::StateMismatch),
        error => canceling::Error::Admission(error),
    }
}

impl SubmissionCanceler for Changes<'_> {
    fn cancel(
        &self,
        input: canceling::Input,
        _: &mut Meter,
    ) -> Result<SubmissionCanceled, canceling::Error> {
        self.allow(input.account, input.device)?;
        let expected = input
            .expected
            .map(|(epoch, sequence)| (epoch, Sequence::from_u64(sequence)));
        let done = self
            .apply(expected, None, |db, last| {
                self.cancellation(db, last, *input.submission.as_bytes())
            })
            .map_err(refused)?;
        let refuse = |error| Err(canceling::Error::Publication(error));
        let canceled = match done.plan.verdict {
            Verdict::Missing => return refuse(refusals::Error::Missing),
            Verdict::Sent => return refuse(refusals::Error::CannotUnsend),
            Verdict::Cancel(canceled) => canceled,
        };
        match done.outcome {
            Ok(next) => Ok(SubmissionCanceled {
                submission: input.submission,
                recipients: done.plan.recipients,
                changed: if canceled { done.plan.recipients } else { 0 },
                old_sequence: done.before.number(),
                new_sequence: next.number(),
            }),
            Err(CommitFailure::Indeterminate(_)) => refuse(refusals::Error::Indeterminate),
            Err(CommitFailure::Rejected(error)) => Err(refused(error)),
        }
    }
}

impl Changes<'_> {
    fn cancellation(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        last: u64,
        submission: Id,
    ) -> Result<Cancellation, snapshot::Error> {
        let args = [self.account.as_bytes(), &submission].map(|id| Arg::Value(Value::Bytes(id)));
        let recipients = singleton(db, "cancel_submission", &args, |row| {
            sequence_within(row, 11, last)?;
            uint(row, 7)
        })?;
        let Some(recipients) = recipients else {
            return Ok(Cancellation {
                submission,
                recipients: 0,
                verdict: Verdict::Missing,
            });
        };
        let recipients = u32::try_from(recipients)
            .ok()
            .filter(|count| (1..=MAX_RECIPIENTS).contains(count))
            .ok_or(snapshot::Error::Integrity)?;
        let (mut seen, mut sent, mut left) = (0, false, false);
        rows(db, "cancel_recipients", &args, |row| {
            sequence_within(row, 13, last)?;
            if uint(row, 0)? != seen {
                return Err(snapshot::Error::Integrity);
            }
            seen += 1;
            let (state, phase) = (uint(row, 2)?, uint(row, 7)?);
            let uncertain = row.get(3) != Some(Value::Bool(false));
            sent |= state == ACCEPTED || uncertain || phase == POSSIBLE;
            left |= state != CANCELED;
            Ok(())
        })?;
        if seen != u64::from(recipients) {
            return Err(snapshot::Error::Integrity);
        }
        Ok(Cancellation {
            submission,
            recipients,
            verdict: if sent {
                Verdict::Sent
            } else {
                Verdict::Cancel(left)
            },
        })
    }
}
