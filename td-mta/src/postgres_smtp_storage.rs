//! PostgreSQL publication of admitted DATA on the SMTP worker.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    format::{row::ReceiptRecipients, Sequence},
    ids::AccountId,
    ports::{Commit, CommitFailure, Deadline, Error},
    postgres_receiving,
    postgres_smtp_receiving::{self as owner, Receiving},
    smtp_admission::{charge, Admissions, Window},
    smtp_ingress::{Ingress, Publication},
    smtp_storage::{Begin, Commits, Completion, Failure, Job, Recipient, Storage},
};
use std::{
    sync::{Arc, Mutex, TryLockError},
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

pub struct Backend<'a> {
    owner: Receiving<'a>,
    clock: Arc<RuntimeClock>,
    generation: u64,
    admitted: Admissions,
    session: Mutex<SessionState<'a>>,
}
struct SessionState<'a> {
    owner: Option<ThreadId>,
    connection: Option<(
        crate::postgres_probe::MutationSession,
        crate::read_slots::ReadPermit<'a>,
    )>,
}
impl SessionState<'_> {
    fn close(&mut self, deadline: Instant) {
        if let Some((connection, permit)) = self.connection.take() {
            connection.retire(deadline);
            drop(permit);
        }
    }
}
impl<'a> Backend<'a> {
    /// `generation` names the pinned local TLS/policy generation used by the
    /// connection owner, independently of the persisted profile generation.
    pub fn new(
        owner: Receiving<'a>,
        clock: Arc<RuntimeClock>,
        generation: u64,
    ) -> Result<Self, Error> {
        if generation == 0 || !std::ptr::eq(owner.clock, clock.as_ref()) || !owner.valid() {
            return Err(Error::Invalid);
        }
        Ok(Self {
            owner,
            clock,
            generation,
            admitted: Admissions::new(),
            session: Mutex::new(SessionState {
                owner: None,
                connection: None,
            }),
        })
    }
}
impl Backend<'_> {
    fn maintain_session(&self, closing: bool) -> Result<(), Error> {
        let mut state = self.session.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Error::Busy,
            TryLockError::Poisoned(_) => Error::Invalid,
        })?;
        if state
            .owner
            .is_some_and(|owner| owner != thread::current().id())
        {
            return Err(Error::Invalid);
        }
        let now = Instant::now();
        if state
            .connection
            .as_ref()
            .is_some_and(|(session, _)| closing || session.needs_retirement(now))
        {
            state.close(
                now.checked_add(Duration::from_millis(100))
                    .ok_or(Error::Invalid)?,
            );
        }
        Ok(())
    }
    fn with_session<T>(
        &self,
        until: Deadline,
        meter: &mut Meter,
        operation: impl FnOnce(
            &mut crate::postgres_probe::MutationSession,
            Deadline,
            &mut Meter,
        ) -> Result<T, owner::Error>,
    ) -> Result<T, owner::Error> {
        let now = Instant::now();
        let deadline = self.clock.deadline_instant(until)?.min(
            now.checked_add(Duration::from_secs(10))
                .ok_or(Error::Invalid)?,
        );
        if now >= deadline {
            return Err(Error::Deadline.into());
        }
        let mut state = self.session.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Error::Busy,
            TryLockError::Poisoned(_) => Error::Invalid,
        })?;
        let owner = thread::current().id();
        if state.owner.is_some_and(|prior| prior != owner) {
            return Err(Error::Invalid.into());
        }
        state.owner = Some(owner);
        if state
            .connection
            .as_ref()
            .is_some_and(|(session, _)| !session.reusable(deadline))
        {
            state.close(deadline);
        }
        // This probe precedes the new SQL job; replacement cannot replay it.
        if state
            .connection
            .as_mut()
            .is_some_and(|(session, _)| session.check_idle(deadline).is_err())
        {
            state.close(deadline);
        }
        let reused = state.connection.is_some();
        if state.connection.is_none() {
            let permit = self.owner.slots.acquire().map_err(|_| Error::Busy)?;
            let mut request = self.owner.loaded.bootstrap.request();
            request.mode = crate::postgres_probe::Mode::Runtime;
            let session = crate::postgres_probe::MutationSession::open_smtp(
                &request,
                deadline,
                1 + self.owner.additional.len(),
            )
            .map_err(|error| {
                owner::Error::Publication(postgres_receiving::Error::Connection(error))
            })?;
            state.connection = Some((session, permit));
        }
        let cap = self.clock.deadline_before(deadline)?;
        let result = operation(
            &mut state.connection.as_mut().ok_or(Error::Invalid)?.0,
            cap,
            meter,
        );
        if reused {
            crate::performance::record(
                crate::performance::Phase::DbReuse,
                Duration::ZERO,
                if result.is_ok() {
                    crate::performance::Outcome::Success
                } else {
                    crate::performance::Outcome::Failed
                },
            );
        }
        if result.is_err()
            || state
                .connection
                .as_ref()
                .is_some_and(|(session, _)| !session.reusable(deadline))
        {
            state.close(deadline);
        }
        result
    }
}
pub struct Delivery<'a, 'b> {
    backend: &'a Backend<'b>,
    ingress: Ingress<'a>,
}
impl<'b> Storage for Backend<'b> {
    type Job<'a>
        = Delivery<'a, 'b>
    where
        Self: 'a;
    fn maintain(&self) -> Result<(), Error> {
        self.maintain_session(false)
    }
    fn close(&self) -> Result<(), Error> {
        self.maintain_session(true)
    }
    fn capacity(&self) -> u64 {
        self.owner.binding.upload_maximum().min(32 * 1024 * 1024) as u64
    }
    fn stopped(&self) -> bool {
        false
    }
    fn ready(&self, account: AccountId, deadline: Deadline) -> Result<(), Error> {
        if self.owner.binding_for(account).is_none() {
            return Err(Error::Forbidden);
        }
        self.owner.ready(deadline).map_err(owner_error)
    }
    fn recipient(
        &self,
        account: AccountId,
        declared_bytes: Option<u64>,
        deadline: Deadline,
    ) -> Result<Recipient, Failure> {
        let mut meter = Meter::new(
            deadline,
            Charge {
                io_bytes: 64 * 1024,
                records: 64,
                ..Charge::default()
            },
        );
        charge(&self.clock, &mut meter, Charge::default())?;
        self.with_session(deadline, &mut meter, |session, cap, _| {
            self.owner
                .recipient_cached(session, account, declared_bytes, cap)
        })
        .map_err(|error| Failure::Refused(owner_error(error)))
    }
    fn begin(
        &self,
        input: Begin<'_, '_>,
        _random: &mut td_crypto::SystemEntropy,
    ) -> Result<Self::Job<'_>, Failure> {
        let window = Window {
            generation: self.generation,
            clock: &self.clock,
            capacity: self.capacity(),
            header: self.owner.binding.header_maximum(),
            recipients: self.owner.binding.recipient_maximum(),
            work: self.owner.binding.work(),
        };
        let deadline = input.deadline;
        let mut ingress = Ingress::open(window, &self.admitted, &self.clock, input, |account| {
            self.owner.binding_for(account).is_some()
        })?;
        let (accounts, meter) = ingress.admission();
        self.with_session(deadline, meter, |session, cap, _| {
            self.owner.ready_cached(session, accounts, cap)
        })
        .map_err(|error| Failure::Refused(owner_error(error)))?;
        ingress.admit()?;
        Ok(Delivery {
            backend: self,
            ingress,
        })
    }
}
impl Job for Delivery<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.ingress.write(bytes)
    }
    fn dkim_input(&self) -> Option<&[u8]> {
        self.ingress.dkim_input()
    }
    fn prepare(&mut self, deadline: Deadline) -> Result<(), Failure> {
        self.ingress.prepare(deadline, None)
    }
    fn prepare_authenticated(
        &mut self,
        deadline: Deadline,
        observed: crate::sender_authentication::Observed,
    ) -> Result<(), Failure> {
        self.ingress.prepare(deadline, Some(observed))
    }
    fn commit(&mut self) -> Result<Completion, Failure> {
        let Publication {
            admission,
            meter,
            message,
            accounts,
            results,
            deadline,
        } = self.ingress.publication()?;
        let mut targets = td_alloc::with_capacity_in(admission, accounts.len())
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        for (account, encoded) in accounts {
            targets.push(postgres_receiving::Target {
                binding: self
                    .backend
                    .owner
                    .binding_for(*account)
                    .ok_or(Failure::Refused(Error::Forbidden))?,
                recipients: ReceiptRecipients::decode(encoded)
                    .map_err(|_| Failure::Refused(Error::Invalid))?,
            });
        }
        let result = self
            .backend
            .with_session(deadline, meter, |session, cap, meter| {
                self.backend.owner.create_fanout_inner(
                    owner::DeliveryWork { admission, meter },
                    &targets,
                    &message,
                    cap,
                    Some(session),
                    results,
                )
            });
        match result {
            Ok(outcome) => {
                let epoch = self.backend.owner.binding.epoch();
                let commits = Commits::with_notices(
                    outcome.accounts.iter().map(|(account, result)| Commit {
                        account: *account,
                        epoch,
                        sequence: Sequence::from_u64(result.new_sequence),
                    }),
                    outcome.notices.iter().map(|(account, notice)| Commit {
                        account: *account,
                        epoch,
                        sequence: Sequence::from_u64(notice.new_sequence),
                    }),
                );
                // A committed account set the reply cannot describe still
                // stops the service.
                Ok(Completion {
                    stop: commits.is_err(),
                    outcome: commits.map_err(CommitFailure::Indeterminate),
                })
            }
            // The uncertain session is discarded; SMTP can retry the delivery.
            Err(owner::Error::Publication(postgres_receiving::Error::Indeterminate)) => {
                Ok(Completion {
                    outcome: Err(CommitFailure::Indeterminate(Error::Busy)),
                    stop: false,
                })
            }
            Err(owner::Error::Publication(postgres_receiving::Error::HeaderLimit)) => {
                Err(Failure::HeaderLimit)
            }
            Err(error) => Err(Failure::Refused(owner_error(error))),
        }
    }
}
fn owner_error(error: owner::Error) -> Error {
    use postgres_receiving::Error as P;
    match error {
        owner::Error::Admission(error) | owner::Error::Publication(P::Input(error)) => error,
        owner::Error::Publication(P::Policy) => Error::Forbidden,
        owner::Error::Publication(P::Capacity) => Error::Capacity,
        owner::Error::Publication(P::Quota) => Error::Quota,
        owner::Error::Publication(P::Indeterminate) => Error::WriterStopped,
        _ => Error::Busy,
    }
}
