//! Changes to one account's mail over JMAP. Each is decided in one
//! snapshot and becomes durable in one transaction. The store refuses that
//! transaction when anything else changed the account after the snapshot;
//! the change is then decided again from what the account holds by now.
use super::{
    publish::{refusal, until, upload, Content, Stop},
    sending::Sending,
    service::{sequence, Service},
    view::{admitted, credential},
    RoleSocket,
};
use crate::{
    clock::RuntimeClock,
    device_credentials::Presented,
    format::Sequence,
    ids::{AccountId, DeviceId, StoreEpoch},
    limits::Limits,
    ports::{CommitFailure, Error},
    sync::{DataState, DataType},
};
use std::{cell::RefCell, ops::Range, time::Instant};
use td_alloc::{Budget, BudgetVec};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort, snapshot,
    write::{Attempt, Failure as Refused, Role, Writer},
};

pub(super) type Id = [u8; 16];

/// What a change was decided on: the account's state the client named.
pub(super) type Expected = Option<(StoreEpoch, Sequence)>;

/// The changes of one JMAP request.
pub(crate) struct Changes<'s> {
    pub(super) service: Service<'s>,
    pub(crate) account: AccountId,
    pub(crate) device: DeviceId,
    pub(super) job: Instant,
    pub(crate) clock: &'s RuntimeClock,
    pub(super) limits: &'s Limits,
    /// None if the account may not send.
    pub(crate) sending: Option<&'s Sending<'s>>,
    /// The account's last change when the request began.
    state: u64,
    link: RefCell<Link<'s>>,
}

struct Link<'s> {
    db: Option<Writer<'s, RoleSocket>>,
    entropy: SystemEntropy,
}

/// A change as one snapshot decided it.
pub(super) trait Plan {
    /// Add what it writes, in order; nothing if the account already is as
    /// asked.
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error>;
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
        limits: &'s Limits,
        job: Instant,
        mut entropy: SystemEntropy,
    ) -> Result<Changes<'s>, Error> {
        let mut db = self.connect(Role::Frontend, job, &mut entropy)?;
        let (admitted, state) = self.read(&mut db, |db| {
            Ok((admitted(db, account, device)?, sequence(db, account)?))
        })?;
        if !admitted {
            return Err(Error::Forbidden);
        }
        Ok(Changes {
            service: *self,
            account,
            device: device.id(),
            job,
            clock,
            limits,
            sending: None,
            state,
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

    /// The state of `kind` when the request began.
    pub(crate) fn state(&self, kind: DataType) -> DataState {
        DataState {
            epoch: self.service.epoch,
            account: self.account,
            kind,
            sequence: Sequence::from_u64(self.state),
        }
    }

    /// The id of something new.
    pub(super) fn random(&self) -> Result<Id, Error> {
        let mut id = [0; 16];
        let mut link = self.link.try_borrow_mut().map_err(|_| Error::Busy)?;
        link.entropy.fill(&mut id)?;
        Ok(id)
    }

    /// Read the account in one snapshot. `read` gets its last change.
    pub(super) fn read<V>(
        &self,
        read: impl FnOnce(&mut Writer<'_, RoleSocket>, u64) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        let service = &self.service;
        let mut link = self.link.try_borrow_mut().map_err(|_| Error::Busy)?;
        let Link { db, entropy } = &mut *link;
        let mut writer = match db.take() {
            Some(writer) => writer,
            None => service.connect(Role::Frontend, self.job, entropy)?,
        };
        let value = service.read(&mut writer, |db| {
            let last = sequence(db, self.account)?;
            read(db, last)
        })?;
        *db = Some(writer);
        Ok(value)
    }

    /// Make the change `plan` finds in the account, whose last change it is
    /// given. The change may store `content`. [`Error::Conflict`] says that
    /// the account is not as expected.
    pub(super) fn apply<P: Plan>(
        &self,
        expected: Expected,
        content: Option<Content<'_>>,
        mut plan: impl FnMut(&mut Writer<'_, RoleSocket>, u64) -> Result<P, snapshot::Error>,
    ) -> Result<Done<P>, Error> {
        let service = &self.service;
        let mut link = self.link.try_borrow_mut().map_err(|_| Error::Busy)?;
        let Link { db, entropy } = &mut *link;
        let mut sent = None;
        loop {
            let mut writer = match db.take() {
                Some(writer) => writer,
                None => {
                    // What a lost connection had sent is gone with it.
                    sent = None;
                    service.connect(Role::Frontend, self.job, entropy)?
                }
            };
            if let (None, Some(content)) = (sent, content) {
                let content = (content.bytes, &content.digest);
                sent = Some(upload(&mut writer, content, self.job, |_| Ok(()))?);
            }
            let (last, plan) = service.read(&mut writer, |db| {
                // The store looks at the device with each change, but there
                // may be nothing to change.
                if !credential(db, self.account, self.device)?.2 {
                    return Ok(Err(Error::Forbidden));
                }
                let last = sequence(db, self.account)?;
                let current = (service.epoch, Sequence::from_u64(last));
                if expected.is_some_and(|expected| expected != current) {
                    return Ok(Err(Error::Conflict));
                }
                Ok(Ok((last, plan(db, last)?)))
            })??;
            let mut calls = Calls::new(service.budget, sent.as_ref())?;
            plan.calls(&mut calls)?;
            let next = if calls.is_empty() {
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
        let selection = &self.service.selection;
        let begin = [
            Value::Bytes(self.account.as_bytes()),
            Value::Uint(last),
            Value::Uint(selection.generation),
            Value::Bytes(&selection.version),
            Value::Bytes(self.device.as_bytes()),
            Value::Bytes(self.service.epoch.as_bytes()),
        ]
        .map(Arg::Value);
        let head = ("publish_begin", begin.as_slice());
        let sent = calls.publish(db, self.account, next, head, until(self.job))?;
        Ok(sent.map(|()| next))
    }
}

/// The calls of one transaction after its first. Each takes the
/// account and, but for a few, the number of the change, then its own values,
/// then its list if it has one.
pub(super) struct Calls<'a> {
    /// The stored handle of the change's content.
    content: Option<&'a [u8; 32]>,
    values: BudgetVec<Value<'a>>,
    items: BudgetVec<Value<'a>>,
    list: BudgetVec<Call>,
}

struct Call {
    name: &'static str,
    numbered: bool,
    /// Which of the values are its own.
    values: Range<usize>,
    /// Which of the items are its own; none if it takes no list.
    items: Range<usize>,
}

impl<'a> Calls<'a> {
    pub(super) fn new(budget: &Budget, content: Option<&'a [u8; 32]>) -> Result<Self, Error> {
        let new = || BudgetVec::new(budget).map_err(|_| Error::Capacity);
        Ok(Self {
            content,
            values: new()?,
            items: new()?,
            list: BudgetVec::new(budget).map_err(|_| Error::Capacity)?,
        })
    }

    /// Whether any of them takes the number of a change.
    pub(super) fn numbered(&self) -> bool {
        self.list.iter().any(|call| call.numbered)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Make the transaction of the call `head` and these, as change number
    /// `next` of `account`.
    pub(super) fn publish(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        account: AccountId,
        next: u64,
        head: (&str, &[Arg<'_>]),
        permit: impl FnMut(Attempt) -> u32,
    ) -> Result<Result<(), Refused>, Error> {
        let budget = self.list.budget();
        let mut args = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let mut arg = |arg| args.try_push(arg).map_err(|_| Error::Capacity);
        for call in &self.list {
            let values = self.values.get(call.values.clone());
            let values = values.ok_or(Error::Corrupt)?.iter().copied();
            let next = call.numbered.then_some(Value::Uint(next));
            let account = Value::Bytes(account.as_bytes());
            for value in std::iter::once(account).chain(next).chain(values) {
                arg(Arg::Value(value))?;
            }
            if !call.items.is_empty() {
                let items = self.items.get(call.items.clone());
                arg(Arg::Array(items.ok_or(Error::Corrupt)?))?;
            }
        }
        let mut all = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let mut add = |name, args| {
            let statement = db.statement(name).ok_or(Error::Corrupt)?;
            all.try_push(CallIn { statement, args })
                .map_err(|_| Error::Capacity)
        };
        add(head.0, head.1)?;
        let mut rest = args.as_slice();
        for call in &self.list {
            let optional = [call.numbered, !call.items.is_empty()];
            let used = 1 + call.values.len() + optional.map(usize::from).iter().sum::<usize>();
            let (own, after) = rest.split_at_checked(used).ok_or(Error::Corrupt)?;
            add(call.name, own)?;
            rest = after;
        }
        Ok(db.publish(&all, permit, |_, _| ()))
    }

    /// The content of the change, as a value of the one call that stores it.
    pub(super) fn content(&self) -> Result<Value<'a>, Error> {
        self.content.map(Value::Blob).ok_or(Error::Corrupt)
    }

    /// Put this in the list of the next call to be added.
    pub(super) fn item(&mut self, value: Value<'a>) -> Result<(), Error> {
        self.items.try_push(value).map_err(|_| Error::Capacity)
    }

    pub(super) fn id(&mut self, id: &'a Id) -> Result<(), Error> {
        self.item(Value::Bytes(id))
    }

    pub(super) fn add(&mut self, name: &'static str, values: &[Value<'a>]) -> Result<(), Error> {
        self.put(name, true, values)
    }

    /// Add a call that does not take the number of the change.
    pub(super) fn add_unnumbered(
        &mut self,
        name: &'static str,
        values: &[Value<'a>],
    ) -> Result<(), Error> {
        self.put(name, false, values)
    }

    fn put(
        &mut self,
        name: &'static str,
        numbered: bool,
        values: &[Value<'a>],
    ) -> Result<(), Error> {
        let (first, item) = self
            .list
            .last()
            .map_or((0, 0), |call| (call.values.end, call.items.end));
        self.values
            .try_extend_from_slice(values)
            .map_err(|_| Error::Capacity)?;
        let call = Call {
            name,
            numbered,
            values: first..self.values.len(),
            items: item..self.items.len(),
        };
        self.list.try_push(call).map_err(|_| Error::Capacity)
    }

    /// Add a call for the ids given since the last one, if there are any.
    pub(super) fn add_ids(
        &mut self,
        name: &'static str,
        value: Option<Value<'a>>,
    ) -> Result<bool, Error> {
        let start = self.list.last().map_or(0, |call| call.items.end);
        let some = start < self.items.len();
        if some {
            self.add(name, value.as_slice())?;
        }
        Ok(some)
    }
}
