//! What a relay does next.
use super::{
    attempt::{first_due, left, Due, Smarthost},
    expire, health,
    notice::{owed, Owed},
    settle::{Attempt, Report, Settled},
    Relay, Step, Turn, Worker,
};
use crate::{
    ports::Error,
    route_health::{Failure, State},
    tddb::{
        change::{Calls, Id, Plan},
        service::DESTINATION,
    },
};
use td_db_types::Value;

/// What is to be done, the most urgent first.
enum Work {
    /// Settle an attempt that nobody works on any more.
    Settle(Attempt),
    /// Open a route that was closed for an operator.
    Repair(State),
    Send(Due),
    Expire(Id),
    Notify(Owed),
}

struct Repair<'a> {
    relay: &'a Relay<'a>,
    /// The closed state, unless something else has opened the route.
    revision: Option<u64>,
    at: i64,
}
impl Step for Repair<'_> {}
impl Plan for Repair<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let Some(revision) = self.revision else {
            return Ok(());
        };
        let values = [
            Value::Text(self.relay.route),
            Value::Bytes(&DESTINATION),
            Value::Uint(revision),
            Value::Time(self.at),
        ];
        calls.add_unnumbered("route_health_repair", &values)
    }
}

impl Relay<'_> {
    /// Do the next thing the account's queue has for this route.
    pub(in crate::tddb) fn step<H: Smarthost>(&self, host: &mut H) -> Result<Turn, Error> {
        let mut worker = Worker::new(self)?;
        if worker.work(true)?.is_none() {
            return Ok(Turn::Idle);
        }
        if !worker.claim()? {
            return Ok(Turn::Busy);
        }
        // Whoever had the route may have done it meanwhile.
        let mut done = worker.turn(host, true);
        if done == Ok(None) {
            done = worker.turn(host, false);
        }
        worker.release();
        done.map(|done| done.unwrap_or(Turn::Idle))
    }
}

impl Worker<'_, '_> {
    /// Do the next thing. None says that it is too early for it: the store
    /// gives up on a few recipients a second, and other work need not wait.
    fn turn<H: Smarthost>(&mut self, host: &mut H, expiry: bool) -> Result<Option<Turn>, Error> {
        let Some((work, at)) = self.work(expiry)? else {
            return Ok(Some(Turn::Idle));
        };
        match work {
            Work::Settle(attempt) => self.recover(&attempt),
            Work::Expire(submission) => return self.expire(submission),
            Work::Repair(state) => self.repair(state),
            Work::Send(due) => self.send(due, host),
            Work::Notify(owed) => self.notify(&owed, at),
        }
        .map(Some)
    }

    /// The next thing to do, and the time it was found. `expiry` says whether
    /// to give up on messages, which goes before sending any.
    fn work(&mut self, expiry: bool) -> Result<Option<(Work, i64)>, Error> {
        let relay = self.relay;
        let selected = self.service.selection.generation;
        let from = self.random()?;
        self.read(|db, now| {
            let work = if let Some(attempt) = left(db, relay)? {
                Some(Work::Settle(attempt))
            } else {
                if expiry && relay.may_age(now.at) {
                    if let Some(late) = expire::first(db, relay, now.at)? {
                        return Ok(Some((Work::Expire(late), now.at)));
                    }
                }
                let health = health(db, relay)?;
                let closed = health.filter(|health| {
                    health
                        .repair_generation
                        .is_some_and(|tried| tried < selected)
                });
                if let Some(state) = closed {
                    return Ok(Some((Work::Repair(state), now.at)));
                }
                let probed = health.filter(|health| health.probe(now.at, relay.patience.probe));
                let open =
                    probed.is_some() || health.is_none_or(|health| health.admit(now.at).is_ok());
                let mut due = None;
                if open {
                    for again in [false, true] {
                        let found = first_due(db, relay, now.at, again)?;
                        due = due.into_iter().chain(found).min_by_key(|due: &Due| due.at);
                    }
                }
                match due.map(|due| probed.map_or(Work::Send(due), Work::Repair)) {
                    None => owed(db, relay, &from)?.map(Work::Notify),
                    work => work,
                }
            };
            Ok(work.map(|work| (work, now.at)))
        })
    }

    /// Settle an attempt that nobody works on any more. How far it got is
    /// what this process still has to record, or else only what the store
    /// knows.
    fn recover(&mut self, attempt: &Attempt) -> Result<Turn, Error> {
        let relay = self.relay;
        let said = relay.unrecorded.take(relay.account, &attempt.id);
        let report = match &said {
            Some(said) => said.report(),
            None => Report::stopped(Failure::Network, true),
        };
        match self.settle(attempt, &report) {
            Ok(Settled::Gone) => self.abandon(attempt)?,
            Ok(_) => {}
            Err(halt) => {
                if let Some(said) = said {
                    let budget = self.service.budget;
                    relay.unrecorded.keep(budget, relay.account, said);
                }
                return Err(halt.into());
            }
        }
        Ok(Turn::Done)
    }

    /// Use the route again: a newer configuration may have what the smart host
    /// refused before, or the smart host a certificate that is right.
    fn repair(&mut self, state: State) -> Result<Turn, Error> {
        let relay = self.relay;
        self.commit(None, |db, now| {
            let same = health(db, relay)?.is_some_and(|now| now.revision == state.revision);
            Ok(Repair {
                relay,
                revision: same.then_some(state.revision),
                at: now.at,
            })
        })?;
        Ok(Turn::Done)
    }
}
