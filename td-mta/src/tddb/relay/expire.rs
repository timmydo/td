//! Giving up on what the smart host did not take in time (QUEUE.md,
//! "Retry, cancellation and retention").
use super::{Halt, Relay, Step, Turn, Worker};
use crate::{
    expiry_mutation::Identity,
    ids::{RouteClaimId, SubmissionExpiryId, SubmissionId},
    ports::Error,
    queue_clock,
    tddb::{
        change::{Calls, Id, Plan},
        service::{capacity, id, sequence_within, uint, DESTINATION},
        RoleSocket,
    },
};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{abort, snapshot, write::Writer};

/// Some recipients of a message, as many as the store gives up on at once.
struct Expired<'a> {
    relay: &'a Relay<'a>,
    submission: Id,
    ordinals: Vec<Value<'static>>,
    operation: Id,
    digest: [u8; 32],
    at: i64,
    last: u64,
}

impl Step for Expired<'_> {}
impl Plan for Expired<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        // Canceled since the look at the queue.
        if self.ordinals.is_empty() {
            return Ok(());
        }
        let [submission, operation] =
            [&self.submission, &self.operation].map(|id| Value::Bytes(id));
        let [at, last] = [Value::Time(self.at), Value::Uint(self.last)];
        for ordinal in &self.ordinals {
            calls.item(*ordinal)?;
        }
        calls.add(
            "submission_expire",
            &[
                submission,
                Value::Text(self.relay.route),
                Value::Bytes(&DESTINATION),
                at,
                Value::Null,
            ],
        )?;
        calls.add(
            "expiry_receipt_stage",
            &[
                operation,
                Value::Bytes(&self.digest),
                submission,
                Value::Uint(self.ordinals.len() as u64),
                at,
                last,
            ],
        )?;
        calls.add_unnumbered("expiry_batch_publish", &[last, at])
    }
}

impl Worker<'_, '_> {
    /// Give up on some recipients of `submission`, whose time was over at
    /// `at`. No attempt is under way on the route.
    pub(super) fn expire(&mut self, submission: Id, at: i64) -> Result<Turn, Error> {
        let relay = self.relay;
        let budget = self.service.budget;
        let lease = self.lease.ok_or(Error::Conflict)?;
        let operation = self.random()?;
        let identity = Identity {
            epoch: self.service.epoch,
            account: relay.account,
            claim: RouteClaimId::from_bytes(lease.operation),
            boot: relay.boot,
            generation: self.service.selection.generation,
            submission: SubmissionId::from_bytes(submission),
            operation: SubmissionExpiryId::from_bytes(operation),
        };
        let digest = identity.digest().ok_or(Error::Crypto)?;
        let sample = relay.sample(at)?;
        let mut guard = relay.guard.lock().map_err(|_| Error::Invalid)?;
        // One batch a second passes, whatever becomes of it.
        let admitted = guard.admit_expiry(sample);
        drop(guard);
        match admitted {
            Ok(_) => {}
            Err(queue_clock::Error::RateLimited | queue_clock::Error::Unstable) => {
                return Ok(Turn::Idle)
            }
            Err(_) => return Err(Error::Invalid),
        }
        let done = self.commit(None, |db, now| {
            let args = [relay.account.as_bytes(), &submission];
            let args = args.map(|id| Arg::Value(Value::Bytes(id)));
            let mut ordinals = Vec::new();
            // As long as there are others the message stays a candidate.
            let _ = snapshot::page(db, "expiry_recipients", &args, |row| {
                sequence_within(row, 11, now.last)?;
                td_alloc::push_in(budget, &mut ordinals, Value::Uint(uint(row, 0)?))
                    .map_err(capacity)
            })?;
            Ok(Expired {
                relay,
                submission,
                ordinals,
                operation,
                digest,
                // The store refuses a time that is ten seconds old.
                at: now.at,
                last: now.last,
            })
        });
        match done {
            Ok(_) => Ok(Turn::Done),
            // Another account's batch came first.
            Err(Halt::Aborted(abort::RATE_LIMITED | abort::NOT_DUE)) => Ok(Turn::Idle),
            Err(halt) => Err(halt.into()),
        }
    }
}

/// A message on the route that expired by `at`, the first one to do so.
pub(super) fn first(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    at: i64,
) -> Result<Option<Id>, snapshot::Error> {
    let args = [
        Value::Bytes(relay.account.as_bytes()),
        Value::Text(relay.route),
        Value::Bytes(&DESTINATION),
        Value::Time(at),
        Value::Time(i64::MIN),
    ]
    .map(Arg::Value);
    snapshot::first(db, "expiry_candidates", &args, |row| id(row, 0))
}
