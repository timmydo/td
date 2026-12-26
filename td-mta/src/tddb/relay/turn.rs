//! What a relay does next.
use super::{
    attempt::{first_due, left, Due, Smarthost},
    expire, health,
    notice::{owed, Owed},
    settle::{Attempt, Report, Settled},
    Halt, Relay, Step, Turn, Worker,
};
use crate::{
    ids::{RouteClaimId, RouteRepairId},
    ports::{Clock, Error, Time},
    queue_clock::Status,
    route_health::{Action, Failure, Key, State},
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
    /// Open a route that was closed until the configuration changed.
    Repair(State),
    Send(Due),
    Expire(Id),
    Notify(Owed),
}

struct Repair<'a> {
    relay: &'a Relay<'a>,
    operation: Id,
    digest: [u8; 32],
    revision: u64,
    at: i64,
}
impl Step for Repair<'_> {}
impl Plan for Repair<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let values = [
            Value::Text(self.relay.route),
            Value::Bytes(&DESTINATION),
            Value::Bytes(&self.operation),
            Value::Bytes(&self.digest),
            Value::Uint(self.revision),
            Value::Time(self.at),
        ];
        calls.add_unnumbered("route_health_repair", &values)
    }
}

impl Relay<'_> {
    /// Do the next thing the account's queue has for this route.
    pub(in crate::tddb) fn step<H: Smarthost>(&self, host: &mut H) -> Result<Turn, Error> {
        let mut worker = Worker::new(self)?;
        if worker.work()?.is_none() {
            return Ok(Turn::Idle);
        }
        if !worker.claim()? {
            return Ok(Turn::Busy);
        }
        // Whoever had the route may have done it meanwhile.
        let done = worker.work().and_then(|work| match work {
            None => Ok(Turn::Idle),
            Some((Work::Settle(attempt), _)) => worker.recover(&attempt),
            Some((Work::Repair(state), _)) => worker.repair(state),
            Some((Work::Send(due), _)) => worker.send(due, host),
            Some((Work::Expire(submission), at)) => worker.expire(submission, at),
            Some((Work::Notify(owed), at)) => worker.notify(&owed, at),
        });
        worker.release();
        done
    }

    /// The store's clock, which said `at` just now.
    pub(super) fn sample(&self, at: i64) -> Result<Time, Error> {
        Ok(Time {
            utc_ms: at,
            monotonic: self.clock.sample()?.monotonic,
        })
    }

    /// What may be done by the store's clock, which said `at` just now.
    pub(super) fn status(&self, at: i64) -> Result<Status, Error> {
        let sample = self.sample(at)?;
        let mut guard = self.guard.lock().map_err(|_| Error::Invalid)?;
        guard.observe(sample).map_err(|_| Error::Invalid)
    }
}

impl Worker<'_, '_> {
    /// The next thing to do, and the time it was found.
    fn work(&mut self) -> Result<Option<(Work, i64)>, Error> {
        let relay = self.relay;
        let selected = self.service.selection.generation;
        let from = self.random()?;
        let at = self.read(|_, now| Ok(now.at))?;
        let status = relay.status(at)?;
        self.read(|db, now| {
            let work = if let Some(attempt) = left(db, relay)? {
                Some(Work::Settle(attempt))
            } else {
                let health = health(db, relay)?;
                let closed = health.filter(|health| {
                    health
                        .repair_generation
                        .is_some_and(|tried| tried < selected)
                });
                if let Some(state) = closed {
                    return Ok(Some((Work::Repair(state), now.at)));
                }
                let open = health.is_none_or(|health| health.admit(now.at).is_ok());
                let mut due = None;
                for (again, may) in [(false, status.fresh_dispatch), (true, status.retry)] {
                    if open && may {
                        let found = first_due(db, relay, now.at, again)?;
                        due = due.into_iter().chain(found).min_by_key(|due: &Due| due.at);
                    }
                }
                let mut work = due.map(Work::Send);
                if work.is_none() && status.expiry {
                    work = expire::first(db, relay, now.at)?.map(Work::Expire);
                }
                match work {
                    None => owed(db, relay, &from)?.map(Work::Notify),
                    work => work,
                }
            };
            Ok(work.map(|work| (work, now.at)))
        })
    }

    /// Settle an attempt whose relay is gone. Only the store knows how far
    /// it got.
    fn recover(&mut self, attempt: &Attempt) -> Result<Turn, Error> {
        let report = Report::stopped(Failure::Network, true);
        if self.settle(attempt, &report)? == Settled::Gone {
            self.abandon(attempt)?;
        }
        Ok(Turn::Done)
    }

    /// Use the route again: a newer configuration may have what the smart
    /// host refused before.
    fn repair(&mut self, state: State) -> Result<Turn, Error> {
        let relay = self.relay;
        let lease = self.lease.ok_or(Halt::Lost)?;
        let operation = self.random()?;
        let key = Key {
            epoch: self.service.epoch,
            account: relay.account,
            route: relay.route,
            destination: &DESTINATION,
            operation: RouteClaimId::from_bytes(lease.operation),
            boot: relay.boot,
            generation: lease.generation,
        };
        let id = RouteRepairId::from_bytes(operation);
        let action = Action::Repair(id, self.service.selection.generation);
        let digest = key.digest(action).ok_or(Error::Crypto)?;
        self.commit(None, |_, now| {
            Ok(Repair {
                relay,
                operation,
                digest,
                revision: state.revision,
                at: now.at,
            })
        })?;
        Ok(Turn::Done)
    }
}
