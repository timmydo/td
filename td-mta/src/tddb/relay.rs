//! Handing what an account wants sent to the smart host.
//!
//! One relay at a time works on a route, under a lease that the store ends
//! by itself. What an attempt has reached is durable before the smart host
//! hears of it, so whoever finds an attempt nobody works on any more knows
//! whether the message can have been taken (QUEUE.md).
pub(super) mod attempt;
mod expire;
pub(super) mod host;
mod notice;
mod retain;
mod run;
mod said;
mod settle;
mod turn;
pub(super) mod wire;

pub use host::{Failed, Host};
pub use said::Unrecorded;

use super::{
    change::{Calls, Id, Plan},
    publish::{refusal, until, upload, Content, Stop},
    service::{id, sequence, uint, Service, DESTINATION},
    RoleSocket,
};
use crate::{
    clock::RuntimeClock,
    ids::{AccountId, BootId, RouteClaimId},
    network_time,
    ports::Error,
    queue_clock::RetryFloor,
    route_health::State,
    route_lease::{Owner, Refusal, LEASE_MS},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::{AbortReason, Arg, Row};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, singleton},
    write::{Failure as Refused, Pending, Role, Writer},
};

/// How long one change, or one look at the queue, may take.
const JOB: Duration = Duration::from_secs(30);
/// How long to try to record what the smart host answered.
const ANSWER: Duration = Duration::from_secs(300);
/// How long a smart host with a wrong certificate is left alone.
const PROBE: Duration = Duration::from_secs(3600);
/// How long to wait for the store's clock to come up to what it said.
const CLOCK: Duration = Duration::from_millis(100);
/// The store ends a lease that is this old.
const LEASE: Duration = Duration::from_millis(LEASE_MS.unsigned_abs());
/// How often it is renewed while the smart host is at work.
const RENEW: Duration = Duration::from_secs(10);
/// How long the connection to the store may be kept.
const CONNECTION: Duration = Duration::from_secs(6 * 3600);

/// How long a relay goes on, or waits, before it does something else.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    /// One change.
    pub change: Duration,
    /// Until a smart host whose certificate was wrong is tried again.
    pub probe: Duration,
    /// To record what the smart host answered. Nobody else knows that.
    pub answer: Duration,
    /// How long the store lets a lease last, and how often it is renewed
    /// while the smart host is at work. Only a test sets them lower.
    pub lease: Duration,
    pub renew: Duration,
}
impl Default for Patience {
    fn default() -> Self {
        Self {
            change: JOB,
            probe: PROBE,
            answer: ANSWER,
            lease: LEASE,
            renew: RENEW,
        }
    }
}

/// One account's way to the smart host.
#[derive(Clone)]
pub struct Relay<'a> {
    pub service: Service<'a>,
    pub account: AccountId,
    pub route: &'a str,
    /// What tells this process from every other.
    pub boot: BootId,
    pub clock: Arc<RuntimeClock>,
    /// The time by the network, if it is known.
    pub network: &'a (dyn Fn() -> Option<i64> + Sync),
    /// Whether this process is told to end.
    pub stop: &'a (dyn Fn() -> bool + Sync),
    pub retry: RetryFloor,
    pub patience: Patience,
    /// The process's, whatever configuration its relays are for.
    pub unrecorded: &'a Unrecorded,
}
impl Relay<'_> {
    /// Whether the store's clock, which said `at` just now, tells the age of
    /// a message. Only then may it be given up on.
    fn may_age(&self, at: i64) -> bool {
        network_time::agrees((self.network)(), at)
    }
}

/// What one turn found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Turn {
    /// There is nothing to do yet.
    Idle,
    /// Another relay is at work.
    Busy,
    Done,
}

/// The right to work on the route, as the store granted it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Lease {
    generation: u64,
    operation: Id,
}

/// What became of a change that the store did not refuse for good.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Made {
    Yes,
    /// It was certainly not made: what it was decided on is no longer so.
    Stale,
    /// It was certainly not made, which says nothing about the lease.
    Again,
}

/// Why the store did not say what became of a change.
enum End {
    Unknown(Pending),
    Failed(Error),
}
impl From<Error> for End {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// Why the store did not take a change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Halt {
    /// This relay no longer holds the route.
    Lost,
    /// Another configuration is selected.
    Configuration,
    /// The store refused it, with the code of its abort.
    Aborted(u16),
    Failed(Error),
}
impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        match error {
            Error::Forbidden => Self::Configuration,
            error => Self::Failed(error),
        }
    }
}
impl From<Refused> for Halt {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Aborted {
                reason: AbortReason::Constraint(code),
                ..
            } if code != abort::POLICY => Self::Aborted(code),
            refused => refusal(refused).into(),
        }
    }
}
impl From<Halt> for Error {
    fn from(halt: Halt) -> Self {
        match halt {
            Halt::Lost => Self::Conflict,
            Halt::Configuration => Self::Forbidden,
            Halt::Aborted(abort::CAPACITY) => Self::Capacity,
            Halt::Aborted(abort::QUOTA) => Self::Quota,
            Halt::Aborted(_) => Self::Corrupt,
            Halt::Failed(error) => error,
        }
    }
}

/// A turn's connection to the store and its lease.
struct Worker<'r, 's> {
    relay: &'r Relay<'s>,
    /// The relay's, but for the configuration once a message is under way.
    service: Service<'s>,
    db: Option<Writer<'s, RoleSocket>>,
    /// Counts the connections. An upload is gone with the one it was sent on.
    link: u64,
    entropy: SystemEntropy,
    lease: Option<Lease>,
    /// When the lease was last known to be good, and when it was last asked.
    held: Instant,
    asked: Instant,
}

/// What a change is decided on.
struct Now {
    /// The account's last change.
    last: u64,
    /// The store's clock, never before the last change.
    at: i64,
}

impl<'r, 's> Worker<'r, 's> {
    fn new(relay: &'r Relay<'s>) -> Result<Self, Error> {
        let now = Instant::now();
        Ok(Self {
            relay,
            service: relay.service,
            db: None,
            link: 0,
            entropy: SystemEntropy::try_new()?,
            lease: None,
            held: now,
            asked: now,
        })
    }

    fn random(&mut self) -> Result<Id, Error> {
        let mut id = [0; 16];
        self.entropy.fill(&mut id)?;
        Ok(id)
    }

    fn connection(&mut self) -> Result<Writer<'s, RoleSocket>, Error> {
        if let Some(db) = self.db.take() {
            return Ok(db);
        }
        self.link += 1;
        let end = Instant::now() + CONNECTION;
        self.service.connect(Role::Relay, end, &mut self.entropy)
    }

    /// Use the connection to the store. It is kept only if that succeeds:
    /// one that failed may be in the middle of something.
    fn with<V, E: From<Error>>(
        &mut self,
        work: impl FnOnce(&Service<'s>, &mut Writer<'s, RoleSocket>) -> Result<V, E>,
    ) -> Result<V, E> {
        let mut db = self.connection()?;
        let value = work(&self.service, &mut db)?;
        self.db = Some(db);
        Ok(value)
    }

    /// Read the account in one snapshot.
    fn read<V>(
        &mut self,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>, Now) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        let account = self.relay.account;
        let mut read = Some(read);
        loop {
            let kept = self.db.is_some();
            let result = self.with(|service, db| {
                service.read(db, |db| {
                    let now = Now {
                        last: sequence(db, account)?,
                        at: db.now().map_err(snapshot::Error::Client)?,
                    };
                    let read = read.take().ok_or(snapshot::Error::Integrity)?;
                    read(db, now)
                })
            });
            match result {
                // The store closes a connection that was idle for long.
                Err(Error::Busy) if kept && read.is_some() => {}
                result => return result,
            }
        }
    }

    /// Make one change, `head` first.
    fn publish(
        &mut self,
        head: (&'static str, &[Arg<'_>]),
        calls: &Calls<'_>,
        next: u64,
        end: Instant,
    ) -> Result<Made, Halt> {
        let account = self.relay.account;
        // A refusal says nothing against the connection.
        let result = self.with(|_, db| {
            let refused = match calls.publish(db, account, next, head, until(end))? {
                Ok(()) => return Ok(None),
                Err(Refused::Unknown { pending, .. }) => return Err(End::Unknown(pending)),
                Err(refused) => refused,
            };
            match Halt::from(refused) {
                Halt::Failed(error) => Err(End::Failed(error)),
                halt => Ok(Some(halt)),
            }
        });
        match result {
            Ok(None) => Ok(Made::Yes),
            Ok(Some(Halt::Aborted(abort::STALE))) => Ok(Made::Stale),
            // Its clock went back a little since it was read.
            Ok(Some(Halt::Aborted(abort::CLOCK))) => {
                std::thread::sleep(CLOCK);
                Ok(Made::Again)
            }
            Ok(Some(halt)) => Err(halt),
            Err(End::Failed(error)) => Err(error.into()),
            Err(End::Unknown(pending)) => {
                match self.service.settle(&pending, end, &mut self.entropy) {
                    Ok(()) => Ok(Made::Yes),
                    Err(Stop::Again) => Ok(Made::Again),
                    Err(Stop::Unknown) => Err(Error::Busy.into()),
                    Err(Stop::Refused(error)) => Err(error.into()),
                }
            }
        }
    }

    /// Take the route. False says that another relay has it.
    fn claim(&mut self) -> Result<bool, Halt> {
        let relay = self.relay;
        let end = Instant::now() + self.relay.patience.change;
        let operation = self.random()?;
        while Instant::now() < end {
            let started = Instant::now();
            let old = self.read(|db, now| {
                let old = owner(db, relay)?;
                Ok((Owner::successor(old.as_ref(), now.at), old))
            })?;
            let (generation, old) = match old {
                (Ok(generation), old) => (generation, old.map_or(0, |old| old.generation)),
                (Err(Refusal::Capacity), _) => return Err(Error::Capacity.into()),
                (Err(Refusal::Clock), _) => {
                    std::thread::sleep(CLOCK);
                    continue;
                }
                (Err(_), _) => return Ok(false),
            };
            let selection = self.service.selection;
            let head = [
                Value::Bytes(relay.account.as_bytes()),
                Value::Text(relay.route),
                Value::Bytes(&DESTINATION),
                Value::Uint(old),
                Value::Bytes(relay.boot.as_bytes()),
                Value::Bytes(&operation),
                Value::Uint(selection.generation),
                Value::Bytes(&selection.version),
            ]
            .map(Arg::Value);
            let calls = Calls::new(self.service.budget, None)?;
            match self.publish(("route_claim", &head), &calls, 0, end) {
                Ok(Made::Yes) => {
                    self.lease = Some(Lease {
                        generation,
                        operation,
                    });
                    (self.held, self.asked) = (started, started);
                    return Ok(true);
                }
                Ok(Made::Stale | Made::Again) => {}
                Err(Halt::Aborted(abort::BUSY)) => return Ok(false),
                Err(halt) => return Err(halt),
            }
        }
        Err(Error::Deadline.into())
    }

    /// Let the lease last from now on.
    fn renew(&mut self) -> Result<(), Halt> {
        let relay = self.relay;
        let lease = self.lease.ok_or(Halt::Lost)?;
        let started = Instant::now();
        let selection = self.service.selection;
        let head = [
            Value::Bytes(relay.account.as_bytes()),
            Value::Text(relay.route),
            Value::Bytes(&DESTINATION),
            Value::Uint(lease.generation),
            Value::Bytes(relay.boot.as_bytes()),
            Value::Bytes(&lease.operation),
            Value::Uint(selection.generation),
            Value::Bytes(&selection.version),
        ]
        .map(Arg::Value);
        let calls = Calls::new(self.service.budget, None)?;
        let end = started + relay.patience.renew;
        match self.publish(("route_renew", &head), &calls, 0, end)? {
            Made::Yes => {
                self.held = started;
                Ok(())
            }
            Made::Stale => {
                self.lease = None;
                Err(Halt::Lost)
            }
            Made::Again => Err(Error::Busy.into()),
        }
    }

    /// Called often until the smart host may have the message. An error says
    /// to leave it at that: the process is to end, or another relay may have
    /// the route.
    fn hold(&mut self) -> Result<(), Error> {
        if (self.relay.stop)() {
            return Err(Error::Conflict);
        }
        self.keep()
    }

    /// Renew the lease when it is time to. An error says that another relay
    /// may have the route.
    fn keep(&mut self) -> Result<(), Error> {
        if self.asked.elapsed() < self.relay.patience.renew {
            return Ok(());
        }
        self.asked = Instant::now();
        let mut renewed = self.renew();
        if renewed == Err(Halt::Configuration) {
            let adopted = self.adopt().map_err(Halt::from);
            renewed = adopted.and_then(|()| self.renew());
        }
        match renewed {
            Ok(()) => Ok(()),
            // The store may be back before the lease ends.
            Err(halt) if halt != Halt::Lost && self.held.elapsed() < self.relay.patience.lease => {
                Ok(())
            }
            Err(_) => Err(Error::Conflict),
        }
    }

    /// Go on under the configuration selected by now. Only for a message the
    /// smart host already hears of: what it says must not be lost.
    fn adopt(&mut self) -> Result<(), Error> {
        self.service.selection = self.with(|service, db| service.selected(db))?;
        Ok(())
    }

    /// Let others have the route. If that fails, the store does it soon.
    fn release(mut self) {
        let relay = self.relay;
        let Some(lease) = self.lease.take() else {
            return;
        };
        let head = [
            Value::Bytes(relay.account.as_bytes()),
            Value::Text(relay.route),
            Value::Bytes(&DESTINATION),
            Value::Uint(lease.generation),
            Value::Bytes(relay.boot.as_bytes()),
            Value::Bytes(&lease.operation),
        ]
        .map(Arg::Value);
        let Ok(calls) = Calls::new(self.service.budget, None) else {
            return;
        };
        let end = Instant::now() + RENEW;
        for _ in 0..3 {
            if self.publish(("route_release", &head), &calls, 0, end) != Ok(Made::Again) {
                break;
            }
        }
    }

    /// Make the change `plan` finds in the account, under the lease. It is
    /// decided again whenever something else changed the account first.
    fn commit<P: Step>(
        &mut self,
        content: Option<Content<'_>>,
        plan: impl FnMut(&mut Writer<'_, RoleSocket>, &Now) -> Result<P, snapshot::Error>,
    ) -> Result<P, Halt> {
        let done = self.decide(content, plan);
        if content.is_some() && done.is_err() {
            // The store keeps few unused uploads of one connection.
            self.db = None;
        }
        done
    }

    fn decide<P: Step>(
        &mut self,
        content: Option<Content<'_>>,
        mut plan: impl FnMut(&mut Writer<'_, RoleSocket>, &Now) -> Result<P, snapshot::Error>,
    ) -> Result<P, Halt> {
        let relay = self.relay;
        let budget = self.service.budget;
        let mut sent = None;
        let end = Instant::now() + self.relay.patience.change;
        while Instant::now() < end {
            let lease = self.lease.ok_or(Halt::Lost)?;
            let handle = match (content, sent) {
                (None, _) => None,
                (_, Some((link, handle))) if link == self.link && self.db.is_some() => Some(handle),
                (Some(content), _) => {
                    let content = (content.bytes, &content.digest);
                    let handle = self.with(|_, db| upload(db, content, end, |_| Ok(())))?;
                    sent = Some((self.link, handle));
                    Some(handle)
                }
            };
            let read = self.read(|db, now| {
                if let Err(refusal) = holds(db, relay, &lease, &now)? {
                    return Ok(Err(refusal));
                }
                let plan = plan(db, &now)?;
                Ok(Ok((now, plan)))
            })?;
            let (now, plan) = match read {
                Ok(read) => read,
                Err(Refusal::Clock) => {
                    std::thread::sleep(CLOCK);
                    continue;
                }
                Err(_) => {
                    self.lease = None;
                    return Err(Halt::Lost);
                }
            };
            if sent.is_some_and(|(link, _)| link != self.link) {
                // The connection was closed before the read.
                continue;
            }
            let mut calls = Calls::new(budget, handle.as_ref())?;
            plan.calls(&mut calls)?;
            if calls.is_empty() {
                return Ok(plan);
            }
            let selection = self.service.selection;
            let version = Value::Bytes(&selection.version);
            let held = [
                Value::Uint(lease.generation),
                Value::Bytes(relay.boot.as_bytes()),
                Value::Bytes(&lease.operation),
                Value::Time(now.at),
            ];
            let account = Value::Bytes(relay.account.as_bytes());
            let route = [Value::Text(relay.route), Value::Bytes(&DESTINATION)];
            let selected = [Value::Uint(selection.generation), version];
            let reserved = plan.reserved().map_or(Value::Null, |id| Value::Bytes(id));
            // Only a change that is numbered advances the account.
            let numbered = calls.numbered();
            let (name, last, reserved) = match numbered {
                true => ("relay_begin", Some(Value::Uint(now.last)), Some(reserved)),
                false => ("relay_hold", None, None),
            };
            let values = std::iter::once(account).chain(last).chain(route);
            let values = values.chain(selected).chain(held).chain(reserved);
            let mut head = td_alloc::with_capacity_in(budget, 11).map_err(|_| Error::Capacity)?;
            head.extend(values.map(Arg::Value));
            let next = now.last.checked_add(1).ok_or(Error::Capacity)?;
            if self.publish((name, &head), &calls, next, end)? == Made::Yes {
                drop(calls);
                return Ok(plan);
            }
        }
        Err(Error::Deadline.into())
    }
}

/// A change under the lease.
trait Step: Plan {
    /// The attempt whose result the store kept room for, if this is it.
    fn reserved(&self) -> Option<&Id> {
        None
    }
}

/// Who has the route, or had it last.
fn owner(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
) -> Result<Option<Owner>, snapshot::Error> {
    let args = [
        Value::Bytes(relay.account.as_bytes()),
        Value::Text(relay.route),
    ]
    .map(Arg::Value);
    let owner = singleton(db, "route_owner", &args, |row| {
        let id = |column| match row.get(column) {
            Some(Value::Null) => Ok(None),
            _ => id(row, column).map(Some),
        };
        let (Some(Value::Bytes(destination)), Some(Value::Time(last_clock))) =
            (row.get(3), row.get(4))
        else {
            return Err(snapshot::Error::Integrity);
        };
        Ok(Owner {
            generation: uint(row, 0)?,
            boot: id(1)?.map(BootId::from_bytes),
            operation: id(2)?.map(RouteClaimId::from_bytes),
            destination: destination
                .try_into()
                .map_err(|_| snapshot::Error::Integrity)?,
            last_clock,
            expires_at: time(row, 5)?,
        })
    })?;
    match owner {
        Some(owner) if !owner.valid() => Err(snapshot::Error::Integrity),
        owner => Ok(owner),
    }
}

/// Whether the route is still held under `lease`. A refusal for the clock
/// says nothing about that.
fn holds(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
    lease: &Lease,
    now: &Now,
) -> Result<Result<(), Refusal>, snapshot::Error> {
    let operation = RouteClaimId::from_bytes(lease.operation);
    let (to, generation) = (&DESTINATION, lease.generation);
    Ok(match owner(db, relay)? {
        Some(owner) => owner.current(relay.boot, operation, to, generation, now.at, true),
        None => Err(Refusal::Stale),
    })
}

/// What the last attempts say about the route.
fn health(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'_>,
) -> Result<Option<State>, snapshot::Error> {
    let args = [
        Value::Bytes(relay.account.as_bytes()),
        Value::Text(relay.route),
        Value::Bytes(&DESTINATION),
    ]
    .map(Arg::Value);
    let state = singleton(db, "route_health_state", &args, |row| {
        let narrow = |value| u32::try_from(value).map_err(|_| snapshot::Error::Integrity);
        Ok(State {
            revision: uint(row, 0)?,
            failure_count: narrow(uint(row, 1)?)?,
            reason: narrow(uint(row, 2)?)?.into(),
            failed_at: time(row, 3)?,
            next_at: time(row, 4)?,
            repair_generation: match row.get(5) {
                Some(Value::Null) => None,
                _ => Some(uint(row, 5)?),
            },
        })
    })?;
    match state {
        Some(state) if !state.valid() => Err(snapshot::Error::Integrity),
        state => Ok(state),
    }
}

/// A time that may be missing.
fn time(row: Row<'_>, column: usize) -> Result<Option<i64>, snapshot::Error> {
    match row.get(column) {
        Some(Value::Null) => Ok(None),
        Some(Value::Time(time)) => Ok(Some(time)),
        _ => Err(snapshot::Error::Integrity),
    }
}
