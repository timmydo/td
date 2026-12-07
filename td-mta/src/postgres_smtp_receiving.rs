//! Fixed-worker SMTP publication ownership; peer admission remains separate.
use crate::{
    admission::work::{Charge, Meter, Stop},
    clock::RuntimeClock,
    ports::{self, Clock, Deadline},
    postgres_input::Loaded,
    postgres_probe,
    postgres_read::ReadSlots,
    postgres_receiving::{self as changes, Message, Target},
    postgres_runtime_profile::Binding,
    postgres_settlement as settlement,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Admission(ports::Error),
    Publication(changes::Error),
}
impl From<ports::Error> for Error {
    fn from(error: ports::Error) -> Self {
        Self::Admission(error)
    }
}

pub(crate) struct DeliveryWork<'a> {
    pub admission: &'a td_alloc::Alloc,
    pub meter: &'a mut Meter,
}

pub struct Receiving<'a> {
    pub loaded: &'a Loaded,
    pub binding: &'a Binding,
    pub additional: &'a [&'a Binding],
    pub slots: &'a ReadSlots,
    pub clock: &'a RuntimeClock,
}
impl Receiving<'_> {
    pub(crate) fn valid(&self) -> bool {
        self.binding.roles().receive()
            && self.loaded.bootstrap.profile() == self.binding.profile()
            && self.additional.len() < crate::config::identities::MAX_ACCOUNTS
            && !self.additional.iter().enumerate().any(|(index, binding)| {
                binding.account() == self.binding.account()
                    || !binding.roles().receive()
                    || binding.epoch() != self.binding.epoch()
                    || binding.selection() != self.binding.selection()
                    || binding.profile() != self.binding.profile()
                    || self
                        .additional
                        .iter()
                        .take(index)
                        .any(|prior| prior.account() == binding.account())
            })
    }
    pub fn binding_for(&self, account: crate::ids::AccountId) -> Option<&Binding> {
        std::iter::once(self.binding)
            .chain(self.additional.iter().copied())
            .find(|binding| binding.account() == account)
    }

    /// A bounded startup/reconnect observation. Every delivery still rechecks
    /// current selection and Inbox inside its publication transaction.
    pub fn ready(&self, until: Deadline) -> Result<(), Error> {
        if !self.valid() {
            return Err(ports::Error::Forbidden.into());
        }
        let deadline = phase(self.clock, until)?;
        let _slot = self.slots.acquire().map_err(|_| ports::Error::Busy)?;
        let mut table = [self.binding; crate::config::identities::MAX_ACCOUNTS];
        let bindings = table
            .get_mut(..1 + self.additional.len())
            .ok_or(ports::Error::Capacity)?;
        let (_, rest) = bindings.split_first_mut().ok_or(ports::Error::Invalid)?;
        rest.copy_from_slice(self.additional);
        let connection = settlement::request(self.loaded);
        changes::ready_many(&connection, deadline, bindings)
            .map(|_| ())
            .map_err(Error::Publication)
    }

    pub(crate) fn ready_cached(
        &self,
        session: &mut postgres_probe::MutationSession,
        accounts: impl ExactSizeIterator<Item = crate::ids::AccountId>,
        until: Deadline,
    ) -> Result<(), Error> {
        if !self.valid() || accounts.len() > 1 + self.additional.len() {
            return Err(ports::Error::Forbidden.into());
        }
        let mut table = [self.binding; crate::config::identities::MAX_ACCOUNTS];
        let bindings = table
            .get_mut(..accounts.len())
            .ok_or(ports::Error::Capacity)?;
        for (slot, account) in bindings.iter_mut().zip(accounts) {
            *slot = self.binding_for(account).ok_or(ports::Error::Forbidden)?;
        }
        changes::fanout::sort_ready_bindings(bindings).map_err(Error::Publication)?;
        session
            .ready(bindings, phase(self.clock, until)?)
            .map_err(Error::Publication)
    }

    /// Admission evidence for one offered RCPT account; publication rechecks.
    pub(crate) fn recipient_cached(
        &self,
        session: &mut postgres_probe::MutationSession,
        account: crate::ids::AccountId,
        declared_bytes: Option<u64>,
        until: Deadline,
    ) -> Result<crate::smtp_storage::Recipient, Error> {
        if !self.valid() {
            return Err(ports::Error::Forbidden.into());
        }
        let binding = self.binding_for(account).ok_or(ports::Error::Forbidden)?;
        let scope = changes::fanout::RecipientScope::new(binding).map_err(Error::Publication)?;
        session
            .recipient(scope, declared_bytes, phase(self.clock, until)?)
            .map_err(Error::Publication)
    }

    /// Publish completed, caller-admitted SMTP input. The trusted caller owns
    /// peer, gateway, recipient and ingress authority; receipt facts are passive.
    pub fn create(
        &self,
        message: &Message<'_>,
        until: Deadline,
        meter: &mut Meter,
    ) -> Result<changes::Outcome, Error> {
        let outcome = self.create_fanout(
            &[Target {
                binding: self.binding,
                recipients: message.receipt.recipients,
            }],
            message,
            until,
            meter,
        )?;
        outcome
            .accounts
            .first()
            .map(|(_, outcome)| *outcome)
            .ok_or(Error::Admission(ports::Error::Invalid))
    }
    pub fn create_fanout(
        &self,
        targets: &[Target<'_>],
        message: &Message<'_>,
        until: Deadline,
        meter: &mut Meter,
    ) -> Result<changes::FanoutOutcome, Error> {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.create_fanout_inner(
            DeliveryWork {
                admission: &admission,
                meter,
            },
            targets,
            message,
            until,
            None,
            None,
        )
    }
    pub(crate) fn create_fanout_inner(
        &self,
        work: DeliveryWork<'_>,
        targets: &[Target<'_>],
        message: &Message<'_>,
        until: Deadline,
        session: Option<&mut postgres_probe::MutationSession>,
        results: Option<crate::sender_authentication::Results>,
    ) -> Result<changes::FanoutOutcome, Error> {
        let DeliveryWork { admission, meter } = work;
        if !self.valid()
            || targets
                .iter()
                .any(|target| self.binding_for(target.binding.account()) != Some(target.binding))
            || message.header_bytes > self.binding.header_maximum()
            || message.receipt.recipients.count() as usize > self.binding.recipient_maximum()
        {
            return Err(ports::Error::Forbidden.into());
        }
        let original = Deadline::after(ports::Tick(0), meter.deadline().tick().0)?;
        let deadline = phase(self.clock, until)?.min(self.clock.deadline_instant(original)?);
        meter
            .charge(
                self.clock.sample()?.monotonic,
                Charge {
                    records: 1,
                    ..Default::default()
                },
            )
            .map_err(stop)?;
        let _slot = if session.is_none() {
            Some(self.slots.acquire().map_err(|_| ports::Error::Busy)?)
        } else {
            None
        };
        let change = {
            let mut timing =
                crate::performance::Timer::start(crate::performance::Phase::SmtpPrepare);
            let change = changes::fanout::prepare_observed(
                admission, targets, message, deadline, meter, self.clock, results,
            )
            .map_err(Error::Publication)?;
            timing.succeeded();
            change
        };
        let length = change
            .length()
            .checked_mul(change.count() as u64)
            .ok_or(ports::Error::Capacity)?;
        meter
            .charge(
                self.clock.sample()?.monotonic,
                Charge {
                    io_bytes: length,
                    records: length.div_ceil(4096)
                        + u64::from(message.receipt.recipients.count())
                        + 1024,
                    ..Default::default()
                },
            )
            .map_err(stop)?;
        let mut timing = crate::performance::Timer::start(crate::performance::Phase::SmtpPublish);
        let outcome = if let Some(session) = session {
            session.publish(admission, &change, deadline)
        } else {
            let connection = settlement::request(self.loaded);
            changes::publish_fanout(admission, &connection, deadline, &change)
        };
        if outcome.is_ok() {
            timing.succeeded();
        }
        drop(timing);
        outcome.map_err(Error::Publication)
    }
}
fn stop(error: Stop) -> ports::Error {
    if error == Stop::Deadline {
        ports::Error::Deadline
    } else {
        ports::Error::Capacity
    }
}
fn phase(clock: &RuntimeClock, until: Deadline) -> Result<Instant, ports::Error> {
    let now = Instant::now();
    let deadline = clock.deadline_instant(until)?.min(
        now.checked_add(Duration::from_secs(10))
            .ok_or(ports::Error::Invalid)?,
    );
    if now >= deadline {
        return Err(ports::Error::Deadline);
    }
    Ok(deadline)
}
