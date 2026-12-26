//! Changes to one account's mail over JMAP. Each is decided in one
//! snapshot and becomes durable in one transaction. The store refuses that
//! transaction when anything else changed the account after the snapshot;
//! the change is then decided again from what the account holds by now.
use super::{
    publish::{refusal, until, Stop},
    service::{sequence, Service},
    view::{admitted, credential},
    RoleSocket,
};
use crate::{
    clock::RuntimeClock,
    device_credentials::Presented,
    format::Sequence,
    ids::{AccountId, DeviceId, StoreEpoch},
    ports::{CommitFailure, Error},
};
use std::{cell::RefCell, ops::Range, time::Instant};
use td_alloc::Budget;
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort, snapshot,
    write::{Failure as Refused, Role, Writer},
};

pub(super) type Id = [u8; 16];

/// What a change was decided on: the account's state the client named.
pub(super) type Expected = Option<(StoreEpoch, Sequence)>;

/// The changes of one JMAP request.
pub(crate) struct Changes<'s> {
    pub(super) service: Service<'s>,
    pub(crate) account: AccountId,
    pub(crate) device: DeviceId,
    job: Instant,
    pub(super) clock: &'s RuntimeClock,
    link: RefCell<Link<'s>>,
}

struct Link<'s> {
    db: Option<Writer<'s, RoleSocket>>,
    entropy: SystemEntropy,
}

/// A change as one snapshot decided it.
pub(super) trait Plan {
    /// What it writes, in order; nothing if the account already is as asked.
    fn calls<'a>(&'a self, budget: &'a Budget) -> Result<Calls<'a>, Error>;
}

pub(super) struct Done<P> {
    pub before: Sequence,
    pub outcome: Result<Sequence, CommitFailure>,
    pub plan: P,
}

impl<'s> Service<'s> {
    /// Change the mail of `account`, if the device may. `job` ends it.
    pub(crate) fn changes(
        &self,
        account: AccountId,
        device: &Presented,
        clock: &'s RuntimeClock,
        job: Instant,
        mut entropy: SystemEntropy,
    ) -> Result<Changes<'s>, Error> {
        let mut db = self.connect(Role::Frontend, job, &mut entropy)?;
        if !self.read(&mut db, |db| admitted(db, account, device))? {
            return Err(Error::Forbidden);
        }
        Ok(Changes {
            service: *self,
            account,
            device: device.id(),
            job,
            clock,
            link: RefCell::new(Link {
                db: Some(db),
                entropy,
            }),
        })
    }
}

impl Changes<'_> {
    /// Refuse a request that is not for this account and device.
    pub(super) fn allow(&self, account: AccountId, device: DeviceId) -> Result<(), Error> {
        if (account, device) == (self.account, self.device) {
            return Ok(());
        }
        Err(Error::Forbidden)
    }

    /// The id of something new.
    pub(super) fn random(&self) -> Result<Id, Error> {
        let mut id = [0; 16];
        let mut link = self.link.try_borrow_mut().map_err(|_| Error::Busy)?;
        link.entropy.fill(&mut id)?;
        Ok(id)
    }

    /// Make the change `plan` finds in the account, whose last change it is
    /// given. [`Error::Conflict`] says that the account is not as expected.
    pub(super) fn apply<P: Plan>(
        &self,
        expected: Expected,
        mut plan: impl FnMut(&mut Writer<'_, RoleSocket>, u64) -> Result<P, snapshot::Error>,
    ) -> Result<Done<P>, Error> {
        let service = &self.service;
        let mut link = self.link.try_borrow_mut().map_err(|_| Error::Busy)?;
        let Link { db, entropy } = &mut *link;
        let mut again = false;
        loop {
            let mut writer = match db.take() {
                Some(writer) => writer,
                None => service.connect(Role::Frontend, self.job, entropy)?,
            };
            let (last, plan) = service.read(&mut writer, |db| {
                // The store looks at the device with each change, but there
                // may be nothing left to change now.
                if again && !credential(db, self.account, self.device)?.2 {
                    return Ok(Err(Error::Forbidden));
                }
                let last = sequence(db, self.account)?;
                let current = (service.epoch, Sequence::from_u64(last));
                if expected.is_some_and(|expected| expected != current) {
                    return Ok(Err(Error::Conflict));
                }
                Ok(Ok((last, plan(db, last)?)))
            })??;
            again = true;
            let calls = plan.calls(service.budget)?;
            let next = if calls.list.is_empty() {
                Ok(last)
            } else {
                match self.publish(&mut writer, last, &calls)? {
                    Ok(next) => Ok(next),
                    Err(Refused::Aborted {
                        reason: AbortReason::Constraint(abort::STALE),
                        ..
                    }) => {
                        *db = Some(writer);
                        continue;
                    }
                    Err(Refused::Unknown { pending, .. }) => {
                        drop(writer);
                        match service.settle(&pending, self.job, entropy) {
                            // Only `last` is followed by this change.
                            Ok(()) => Ok(last.saturating_add(1)),
                            Err(Stop::Again) => continue,
                            Err(Stop::Unknown) => Err(CommitFailure::Indeterminate(Error::Busy)),
                            Err(Stop::Refused(error)) => return Err(error),
                        }
                    }
                    Err(error) => return Err(refusal(error)),
                }
            };
            drop(calls);
            return Ok(Done {
                before: Sequence::from_u64(last),
                outcome: next.map(Sequence::from_u64),
                plan,
            });
        }
    }

    /// Write `calls` as the change after `last`, and return its number.
    fn publish(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        last: u64,
        calls: &Calls<'_>,
    ) -> Result<Result<u64, Refused>, Error> {
        let next = last.checked_add(1).ok_or(Error::Capacity)?;
        let account = Value::Bytes(self.account.as_bytes());
        let selection = &self.service.selection;
        let begin = [
            account,
            Value::Uint(last),
            Value::Bool(true),
            Value::Uint(selection.generation),
            Value::Bytes(&selection.version),
            Value::Bytes(self.device.as_bytes()),
        ]
        .map(Arg::Value);
        let budget = self.service.budget;
        let count = calls.list.len();
        let mut args = td_alloc::with_capacity_in(budget, count).map_err(|_| Error::Capacity)?;
        for call in &calls.list {
            let mut row = [Arg::Value(Value::Null); 6];
            let values = [account, Value::Uint(next)];
            let values = values.into_iter().chain(call.values.into_iter().flatten());
            let ids = calls.ids.get(call.ids.clone()).ok_or(Error::Corrupt)?;
            let ids = (!call.ids.is_empty()).then_some(Arg::Array(ids));
            let mut used = 0;
            for (slot, arg) in row.iter_mut().zip(values.map(Arg::Value).chain(ids)) {
                *slot = arg;
                used += 1;
            }
            args.push((row, used));
        }
        let mut all = td_alloc::with_capacity_in(budget, count + 1).map_err(|_| Error::Capacity)?;
        let mut add = |name, args| {
            let statement = db.statement(name).ok_or(Error::Corrupt)?;
            all.push(CallIn { statement, args });
            Ok::<_, Error>(())
        };
        add("publish_begin", begin.as_slice())?;
        for (call, (row, used)) in calls.list.iter().zip(&args) {
            add(call.name, row.get(..*used).ok_or(Error::Corrupt)?)?;
        }
        Ok(db.publish(&all, until(self.job), |_, _| next))
    }
}

/// The calls of one transaction after `publish_begin`. Each takes the
/// account and the number of the change, then its own values and ids.
pub(super) struct Calls<'a> {
    budget: &'a Budget,
    ids: Vec<Value<'a>>,
    list: Vec<Call<'a>>,
}

struct Call<'a> {
    name: &'static str,
    values: [Option<Value<'a>>; 3],
    /// Which of the ids are its own; none if it takes no list.
    ids: Range<usize>,
}

impl<'a> Calls<'a> {
    pub(super) fn new(budget: &'a Budget) -> Self {
        Self {
            budget,
            ids: Vec::new(),
            list: Vec::new(),
        }
    }

    /// Give the next call to be added this id too.
    pub(super) fn id(&mut self, id: &'a Id) -> Result<(), Error> {
        td_alloc::push_in(self.budget, &mut self.ids, Value::Bytes(id)).map_err(|_| Error::Capacity)
    }

    pub(super) fn add(
        &mut self,
        name: &'static str,
        values: [Option<Value<'a>>; 3],
    ) -> Result<(), Error> {
        let start = self.list.last().map_or(0, |call| call.ids.end);
        let call = Call {
            name,
            values,
            ids: start..self.ids.len(),
        };
        td_alloc::push_in(self.budget, &mut self.list, call).map_err(|_| Error::Capacity)
    }

    /// Add a call for the ids given since the last one, if there are any.
    pub(super) fn add_ids(
        &mut self,
        name: &'static str,
        value: Option<Value<'a>>,
    ) -> Result<bool, Error> {
        let start = self.list.last().map_or(0, |call| call.ids.end);
        let some = start < self.ids.len();
        if some {
            self.add(name, [value, None, None])?;
        }
        Ok(some)
    }
}
