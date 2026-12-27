//! How far an attempt got, made durable for each recipient it is for
//! (QUEUE.md, "Attempt and restart transitions").
use super::{health, wire::Reply, Halt, Lease, Now, Relay, Step, Worker};
use crate::{
    format::row::MAX_SMTP_REPLY,
    ids::{AttemptId, BootId, RouteClaimId},
    ports::Error,
    queue_clock::retry::retry_delay,
    route_health::{Action, Failure, Key},
    tddb::{
        change::{Calls, Id, Plan},
        service::{capacity, sequence_within, uint, DESTINATION},
        RoleSocket,
    },
};
use std::borrow::Cow;
use td_alloc::{extend_from_slice_in, push_in, string_in, Budget};
use td_crypto::SystemEntropy;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, rows, singleton},
    write::Writer,
};

/// Recipient states and phases (QUEUE.md, "Recipient state invariants").
const SENDING: u64 = 2;
const RETRY: u64 = 3;
const ACCEPTED: u64 = 4;
const FAILED: u64 = 5;
const UNKNOWN: u64 = 7;
pub(super) const PREPARED: u64 = 1;
const BODY: u64 = 2;
const POSSIBLE: u64 = 3;
const FINAL: u64 = 4;
/// Why a recipient is where it is.
const TEMPORARY: u64 = 1;
const PERMANENT: u64 = 2;
const UNCERTAIN: u64 = 9;
/// The bytes of all that a smart host says about one message which are kept.
/// The recipients of one attempt share them, 655 or more for each answer.
const REPLIES: usize = 128 * 1024;

/// An attempt as the store has it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Attempt {
    pub(super) id: Id,
    pub(super) submission: Id,
    /// Whoever began it.
    pub(super) boot: BootId,
    pub(super) lease: Lease,
}

/// What happened since the store last heard of the attempt.
#[derive(Clone, Copy)]
pub(super) enum Reached<'a> {
    /// The smart host is ready for the message.
    Body,
    /// All of the message but its end is sent.
    Possible,
    /// It answered for the message as a whole.
    Answer(&'a Reply),
    /// It did not, for this reason. `ended` says that the end of the message
    /// may have been sent.
    Stopped { reason: Failure, ended: bool },
}

/// What the smart host said to each recipient, by ordinal, as far as known.
pub(super) type Replies = [(u32, Option<Reply>)];

pub(super) struct Report<'a> {
    pub(super) replies: &'a Replies,
    pub(super) reached: Reached<'a>,
    /// What the attempt says about the route, if it says anything.
    pub(super) route: Option<Failure>,
}

impl Report<'_> {
    pub(super) fn stopped(reason: Failure, ended: bool) -> Self {
        Self {
            replies: &[],
            reached: Reached::Stopped { reason, ended },
            route: None,
        }
    }
}

/// A recipient of the attempt that nothing is settled for yet.
struct Current {
    ordinal: u64,
    phase: u64,
    rcpt: Option<String>,
    data: Option<String>,
    uncertain: bool,
    attempts: u32,
}

struct Next<'a> {
    ordinal: u64,
    prior: u64,
    state: u64,
    uncertain: bool,
    phase: u64,
    rcpt: Option<Cow<'a, str>>,
    data: Option<Cow<'a, str>>,
    retry: Option<i64>,
    reason: u64,
}

struct Health {
    failure: Option<Failure>,
    digest: [u8; 32],
    revision: u64,
    next: i64,
    repair: Option<u64>,
}

struct Settlement<'a> {
    route: &'a str,
    attempt: Attempt,
    next: Vec<Next<'a>>,
    /// The ordinals the end of the message is about to be sent for, or was.
    reserve: Vec<u8>,
    consume: Vec<u8>,
    health: Option<Health>,
    last: u64,
    at: i64,
    /// Nothing is left to settle: it was canceled, or somebody did it.
    gone: bool,
    /// Somebody is still to get the message in this attempt.
    open: bool,
}

impl Step for Settlement<'_> {
    fn reserved(&self) -> Option<&Id> {
        (!self.consume.is_empty()).then_some(&self.attempt.id)
    }
}

impl Plan for Settlement<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if self.next.is_empty() {
            return Ok(());
        }
        let attempt = Value::Bytes(&self.attempt.id);
        let submission = Value::Bytes(&self.attempt.submission);
        let [route, destination] = [Value::Text(self.route), Value::Bytes(&DESTINATION)];
        let [generation, boot, operation] = [
            Value::Uint(self.attempt.lease.generation),
            Value::Bytes(self.attempt.boot.as_bytes()),
            Value::Bytes(&self.attempt.lease.operation),
        ];
        if !self.reserve.is_empty() {
            calls.add("attempt_reserve", &[attempt, Value::Bytes(&self.reserve)])?;
        }
        if !self.consume.is_empty() {
            calls.add("attempt_consume", &[attempt, Value::Bytes(&self.consume)])?;
        }
        let failed = self
            .health
            .as_ref()
            .and_then(|health| Some((health, health.failure?)));
        if let Some((health, failure)) = failed {
            calls.add_unnumbered("route_receipts_expire", &[route])?;
            let reason = Value::Uint(failure.code().unsigned_abs());
            let repair = health.repair.map_or(Value::Null, Value::Uint);
            calls.add_unnumbered(
                "route_health_fail",
                &[
                    route,
                    destination,
                    generation,
                    boot,
                    operation,
                    attempt,
                    Value::Bytes(&health.digest),
                    Value::Uint(health.revision),
                    reason,
                    Value::Time(self.at),
                    Value::Time(health.next),
                    repair,
                ],
            )?;
        }
        // Whole they may be more than one transaction takes.
        let most = MAX_SMTP_REPLY.min(REPLIES / 2 / self.next.len().max(1));
        let text = |text: &'a Option<Cow<'_, str>>| {
            let start = |text: &'a str| text.get(..text.floor_char_boundary(most));
            let text = text.as_deref().and_then(start);
            text.map_or(Value::Null, Value::Text)
        };
        for next in &self.next {
            calls.add(
                "recipient_settle",
                &[
                    submission,
                    attempt,
                    Value::Uint(next.ordinal),
                    Value::Uint(next.prior),
                    Value::Uint(next.state),
                    Value::Bool(next.uncertain),
                    Value::Uint(next.phase),
                    text(&next.rcpt),
                    text(&next.data),
                    next.retry.map_or(Value::Null, Value::Time),
                    Value::Uint(next.reason),
                ],
            )?;
        }
        let ended = self.next.iter().any(|next| next.state != SENDING);
        calls.add(
            "attempt_settle",
            &[
                submission,
                attempt,
                route,
                destination,
                generation,
                boot,
                operation,
                Value::Time(self.at),
                Value::Uint(u64::from(ended)),
                Value::Bool(self.open),
            ],
        )?;
        if let Some(health) = self
            .health
            .as_ref()
            .filter(|health| health.failure.is_none())
        {
            calls.add(
                "attempt_acceptance_receipt_add",
                &[
                    attempt,
                    Value::Uint(FINAL),
                    Value::Bytes(&health.digest),
                    Value::Uint(self.next.len() as u64),
                    Value::Uint(self.last),
                ],
            )?;
            calls.add_unnumbered("route_receipts_expire", &[route])?;
            calls.add_unnumbered(
                "route_health_reset",
                &[
                    route,
                    destination,
                    generation,
                    boot,
                    operation,
                    attempt,
                    Value::Bytes(&health.digest),
                    Value::Uint(health.revision),
                    Value::Time(self.at),
                ],
            )?;
        }
        Ok(())
    }
}

/// What became of an attempt after a report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Settled {
    /// It goes on for the recipients the report leaves it.
    Open,
    /// It is over.
    Over,
    /// It was over before: the message was canceled, or another relay
    /// settled it.
    Gone,
}

impl Worker<'_, '_> {
    /// Make durable what `report` says of `attempt`.
    pub(super) fn settle(
        &mut self,
        attempt: &Attempt,
        report: &Report<'_>,
    ) -> Result<Settled, Halt> {
        let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
        let relay = self.relay;
        let budget = self.service.budget;
        let selection = self.service.selection.generation;
        // A route's health is for the relay that has the route to judge.
        let judge = self.lease == Some(attempt.lease) && attempt.boot == relay.boot;
        // A failure under the last configuration says nothing about this one.
        let tried = self.service.selection == relay.service.selection;
        let done = self.commit(None, |db, now| {
            let mut settlement = Settlement {
                route: relay.route,
                attempt: *attempt,
                next: Vec::new(),
                reserve: Vec::new(),
                consume: Vec::new(),
                health: None,
                last: now.last,
                at: now.at,
                open: false,
                gone: false,
            };
            let expires = expires(db, relay, attempt, now)?;
            let current = current(db, relay, budget, attempt, now)?;
            if expires.is_none() || current.is_empty() {
                settlement.gone = true;
                return Ok(settlement);
            }
            let expires = expires.unwrap_or(now.at);
            // The same for all, so that they get the next copy together.
            let mut drawn = None;
            for row in current {
                let next = next(row, report, |attempts| {
                    let delay = match drawn {
                        Some((count, delay)) if count == attempts => delay,
                        _ => retry_delay(&mut entropy, attempts, relay.retry)
                            .map_err(|_| snapshot::Error::Integrity)?,
                    };
                    drawn = Some((attempts, delay));
                    // At its end it waits for expiry and is not sent again.
                    Ok(now.at.saturating_add(delay).min(expires))
                })?;
                settlement.open |= next.state == SENDING;
                // Nothing new, as when an answer of the store was lost.
                if next.prior == next.phase {
                    continue;
                }
                let list = if next.phase == POSSIBLE {
                    Some(&mut settlement.reserve)
                } else if next.prior == POSSIBLE {
                    Some(&mut settlement.consume)
                } else {
                    None
                };
                if let Some(list) = list {
                    let ordinal = u32::try_from(next.ordinal).map_err(capacity)?;
                    extend_from_slice_in(budget, list, &ordinal.to_be_bytes()).map_err(capacity)?;
                }
                push_in(budget, &mut settlement.next, next).map_err(capacity)?;
            }
            if judge && !settlement.next.is_empty() {
                let verdict = match (&report.reached, report.route) {
                    (_, Some(failure)) => tried.then_some(Some(failure)),
                    (Reached::Answer(answer), None) if !answer.refuses() => Some(None),
                    _ => None,
                };
                if let Some(failure) = verdict {
                    settlement.health = judged(db, relay, attempt, failure, |failures| {
                        let delay = retry_delay(&mut entropy, failures, relay.retry)
                            .map_err(|_| snapshot::Error::Integrity)?;
                        Ok((now.at.saturating_add(delay), selection))
                    })?;
                }
            }
            Ok(settlement)
        })?;
        Ok(match (done.gone, done.open) {
            (true, _) => Settled::Gone,
            (false, true) => Settled::Open,
            (false, false) => Settled::Over,
        })
    }

    /// End an attempt whose message was canceled.
    pub(super) fn abandon(&mut self, attempt: &Attempt) -> Result<(), Halt> {
        let route = self.relay.route;
        self.commit(None, |_, _| {
            Ok(Abandoned {
                route,
                attempt: attempt.id,
            })
        })
        .map(drop)
    }
}

struct Abandoned<'a> {
    route: &'a str,
    attempt: Id,
}
impl Step for Abandoned<'_> {}
impl Plan for Abandoned<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let values = [Value::Text(self.route), Value::Bytes(&self.attempt)];
        calls.add_unnumbered("release_canceled", &values)
    }
}

/// When the message of a live attempt expires.
fn expires(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    attempt: &Attempt,
    now: &Now,
) -> Result<Option<i64>, snapshot::Error> {
    let args = [relay.account.as_bytes(), &attempt.id].map(|id| Arg::Value(Value::Bytes(id)));
    let live = singleton(db, "attempt_row", &args, |row| {
        Ok(row.get(6) == Some(Value::Bool(true)))
    })?;
    if live != Some(true) {
        return Ok(None);
    }
    let args = [
        Value::Bytes(relay.account.as_bytes()),
        Value::Bytes(&attempt.submission),
        Value::Text(relay.route),
        Value::Bytes(&DESTINATION),
    ]
    .map(Arg::Value);
    let expires = singleton(db, "envelope_submission", &args, |row| {
        sequence_within(row, 5, now.last)?;
        match (row.get(3), row.get(4)) {
            (Some(Value::Time(expires)), Some(Value::Null)) => Ok(Some(expires)),
            _ => Ok(None),
        }
    })?;
    Ok(expires.flatten())
}

fn current(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    budget: &Budget,
    attempt: &Attempt,
    now: &Now,
) -> Result<Vec<Current>, snapshot::Error> {
    let args = [relay.account.as_bytes(), &attempt.submission, &attempt.id]
        .map(|id| Arg::Value(Value::Bytes(id)));
    let mut found = Vec::new();
    rows(db, "attempt_recipients", &args, |row| {
        sequence_within(row, 5, now.last)?;
        let text = |column| match row.get(column) {
            Some(Value::Null) => Ok(None),
            Some(Value::Text(text)) => string_in(budget, text).map(Some).map_err(capacity),
            _ => Err(snapshot::Error::Integrity),
        };
        let current = Current {
            ordinal: uint(row, 0)?,
            phase: uint(row, 1)?,
            rcpt: text(2)?,
            data: text(3)?,
            uncertain: row.get(7) != Some(Value::Bool(false)),
            attempts: u32::try_from(uint(row, 8)?).map_err(|_| snapshot::Error::Integrity)?,
        };
        push_in(budget, &mut found, current).map_err(capacity)
    })?;
    Ok(found)
}

/// Where a recipient is after `report`. `retry` says when to try again after
/// so many attempts.
fn next<'a>(
    row: Current,
    report: &'a Report<'a>,
    retry: impl FnOnce(u32) -> Result<i64, snapshot::Error>,
) -> Result<Next<'a>, snapshot::Error> {
    let mut replies = report.replies.iter();
    let said = replies
        .find(|(ordinal, _)| u64::from(*ordinal) == row.ordinal)
        .and_then(|(_, reply)| reply.as_ref());
    let mut next = Next {
        ordinal: row.ordinal,
        prior: row.phase,
        state: SENDING,
        uncertain: row.uncertain,
        phase: row.phase,
        rcpt: row.rcpt.map(Cow::Owned),
        data: row.data.map(Cow::Owned),
        retry: None,
        reason: 0,
    };
    if let Some(said) = said.filter(|_| row.phase == PREPARED) {
        next.rcpt = Some(Cow::Borrowed(&said.0));
        next.data = None;
    }
    let refused = said.filter(|said| row.phase == PREPARED && said.refuses());
    let refusal = match (refused, report.reached) {
        (Some(said), _) => said,
        (None, Reached::Body) => {
            if row.phase == PREPARED && said.is_none() {
                return Err(snapshot::Error::Integrity);
            }
            next.phase = row.phase.max(BODY);
            return Ok(next);
        }
        (None, Reached::Possible) => {
            next.phase = POSSIBLE;
            return Ok(next);
        }
        (None, Reached::Answer(answer)) => {
            next.data = Some(Cow::Borrowed(&answer.0));
            if !answer.refuses() {
                (next.state, next.phase) = (ACCEPTED, FINAL);
                return Ok(next);
            }
            if said.is_none() && row.phase == PREPARED {
                next.rcpt = None;
            }
            answer
        }
        (None, Reached::Stopped { reason, ended }) => {
            let lost = ended && row.phase == POSSIBLE;
            next.uncertain |= lost;
            next.state = if next.uncertain { UNKNOWN } else { RETRY };
            next.phase = FINAL;
            next.reason = if lost {
                UNCERTAIN
            } else {
                reason.code().unsigned_abs()
            };
            next.retry = Some(retry(row.attempts)?);
            return Ok(next);
        }
    };
    let permanent = refusal.class() == Some(5);
    next.state = match (next.uncertain, permanent) {
        (true, _) => UNKNOWN,
        (false, true) => FAILED,
        (false, false) => RETRY,
    };
    next.phase = FINAL;
    next.reason = if permanent { PERMANENT } else { TEMPORARY };
    if !permanent {
        next.retry = Some(retry(row.attempts)?);
    }
    Ok(next)
}

/// What an attempt changes in the health of its route: `failure`, or that it
/// was accepted. `next` says when the route may be tried after so many
/// failures, and which configuration was tried.
fn judged(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    attempt: &Attempt,
    failure: Option<Failure>,
    next: impl FnOnce(u32) -> Result<(i64, u64), snapshot::Error>,
) -> Result<Option<Health>, snapshot::Error> {
    let state = health(db, relay)?;
    let failures = state.map_or(0, |state| state.failure_count);
    let id = AttemptId::from_bytes(attempt.id);
    let (action, next, repair) = match failure {
        // One that is well stays so.
        None if failures == 0 => return Ok(None),
        None => (Action::Success(id), 0, None),
        Some(failure) => {
            let failures = failures.checked_add(1).ok_or(snapshot::Error::Capacity)?;
            let (next, generation) = next(failures)?;
            let repair = matches!(failure, Failure::Tls | Failure::Auth).then_some(generation);
            (Action::Failure(id, failure), next, repair)
        }
    };
    let key = Key {
        epoch: relay.service.epoch,
        account: relay.account,
        route: relay.route,
        destination: &DESTINATION,
        operation: RouteClaimId::from_bytes(attempt.lease.operation),
        boot: attempt.boot,
        generation: attempt.lease.generation,
    };
    Ok(Some(Health {
        failure,
        digest: key.digest(action).ok_or(snapshot::Error::Capacity)?,
        revision: state.map_or(0, |state| state.revision),
        next,
        repair,
    }))
}
