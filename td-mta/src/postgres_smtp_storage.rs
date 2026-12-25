//! Admitted DATA memory with PostgreSQL publication on the SMTP worker.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    format::{
        row::{ReceiptRecipients, ReceiptTls, SmtpReceipt, MAX_RECEIPT_BYTES},
        Sequence,
    },
    ids::AccountId,
    ports::{Clock, Commit, CommitFailure, Deadline, Error},
    postgres_receiving::{self, Message},
    postgres_smtp_receiving::{self as owner, Receiving},
    smtp_admission::{charge, Accepted, Admissions, Permit, Window},
    smtp_storage::{Begin, Commits, Completion, Failure, Job, Recipient, Storage},
};
use std::{
    net::IpAddr,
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
        crate::postgres_read::ReadPermit<'a>,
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
enum Stage {
    Writing,
    Prepared(Deadline, Option<crate::sender_authentication::Observed>),
    Done,
}
pub struct Delivery<'a, 'b> {
    admission: td_alloc::Alloc,
    backend: &'a Backend<'b>,
    meter: Meter,
    deadline: Deadline,
    stage: Stage,
    failure: Option<Failure>,
    bytes: Vec<u8>,
    maximum: usize,
    hostname: String,
    ehlo: String,
    reverse: String,
    recipients: Vec<u8>,
    account_recipients: Vec<(AccountId, Vec<u8>)>,
    peer: IpAddr,
    tls: ReceiptTls,
    extended: bool,
    header_bytes: usize,
    received_at: i64,
    // Release capacity after this job's resident allocations have been dropped.
    _permit: Permit<'a>,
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
        let Accepted {
            permit,
            settings,
            envelope,
            extended,
            maximum,
            mut meter,
        } = Window {
            generation: self.generation,
            clock: &self.clock,
            capacity: self.capacity(),
            header: self.owner.binding.header_maximum(),
            recipients: self.owner.binding.recipient_maximum(),
            work: self.owner.binding.work(),
        }
        .start(&self.admitted, &input, |account| {
            self.owner.binding_for(account).is_some()
        })?;
        let admission = input.admission;
        let bytes = td_alloc::with_capacity_in(&admission, maximum)
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        let mut recipients = td_alloc::with_capacity_in(&admission, MAX_RECEIPT_BYTES)
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        recipients.resize(MAX_RECEIPT_BYTES, 0);
        let mut addresses = td_alloc::with_capacity_in(&admission, envelope.recipients.len())
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        addresses.resize(envelope.recipients.len(), "");
        let length =
            crate::smtp_admission::encode_envelope(envelope, &mut addresses, &mut recipients)?;
        recipients.truncate(length);
        let mut account_recipients =
            td_alloc::with_capacity_in(&admission, crate::config::identities::MAX_ACCOUNTS)
                .map_err(|_| Failure::Refused(Error::Capacity))?;
        crate::smtp_admission::groups(envelope, &mut addresses, |account, group| {
            let mut encoded = td_alloc::with_capacity_in(&admission, MAX_RECEIPT_BYTES)
                .map_err(|_| Failure::Refused(Error::Capacity))?;
            encoded.resize(MAX_RECEIPT_BYTES, 0);
            let length = ReceiptRecipients::encode(group, &mut encoded)
                .map_err(|_| Failure::Refused(Error::Invalid))?
                .encoded()
                .len();
            encoded.truncate(length);
            account_recipients.push((account, encoded));
            Ok(())
        })?;
        let hostname = copy(&admission, settings.hostname)?;
        let ehlo = copy(&admission, &envelope.ehlo)?;
        let reverse = copy(&admission, &envelope.reverse_path)?;
        self.with_session(input.deadline, &mut meter, |session, cap, _| {
            self.owner.ready_cached(
                session,
                account_recipients.iter().map(|(account, _)| *account),
                cap,
            )
        })
        .map_err(|error| Failure::Refused(owner_error(error)))?;
        let time = self.clock.sample().map_err(Failure::Refused)?;
        charge(&self.clock, &mut meter, Charge::default())?;
        Ok(Delivery {
            backend: self,
            meter,
            deadline: input.deadline,
            stage: Stage::Writing,
            failure: None,
            bytes,
            maximum,
            hostname,
            ehlo,
            reverse,
            admission,
            recipients,
            account_recipients,
            peer: input.peer,
            tls: input.tls,
            extended,
            header_bytes: input.header_bytes,
            received_at: time.utc_ms,
            _permit: permit,
        })
    }
}
impl Delivery<'_, '_> {
    fn write_inner(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if !matches!(self.stage, Stage::Writing) || bytes.len() > 1000 || bytes.is_empty() {
            return Err(Failure::Refused(Error::Invalid));
        }
        charge(
            &self.backend.clock,
            &mut self.meter,
            Charge {
                io_bytes: bytes.len() as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|n| n > self.maximum)
        {
            return Err(Failure::Refused(Error::Quota));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}
impl Delivery<'_, '_> {
    fn prepare_observed(
        &mut self,
        deadline: Deadline,
        observed: Option<crate::sender_authentication::Observed>,
    ) -> Result<(), Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if !matches!(self.stage, Stage::Writing) {
            return Err(Failure::Refused(Error::Conflict));
        }
        let deadline = deadline.min(self.deadline);
        if deadline.expired(self.backend.clock.monotonic().map_err(Failure::Refused)?) {
            self.failure = Some(Failure::Refused(Error::Deadline));
            return Err(Failure::Refused(Error::Deadline));
        }
        charge(&self.backend.clock, &mut self.meter, Charge::default())?;
        self.stage = Stage::Prepared(deadline, observed);
        Ok(())
    }
}
impl Job for Delivery<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.write_inner(bytes);
        self.failure = result.err();
        result
    }
    fn dkim_input(&self) -> Option<&[u8]> {
        (self.failure.is_none() && matches!(self.stage, Stage::Writing))
            .then_some(self.bytes.as_slice())
    }
    fn prepare(&mut self, deadline: Deadline) -> Result<(), Failure> {
        self.prepare_observed(deadline, None)
    }
    fn prepare_authenticated(
        &mut self,
        deadline: Deadline,
        observed: crate::sender_authentication::Observed,
    ) -> Result<(), Failure> {
        self.prepare_observed(deadline, Some(observed))
    }
    fn commit(&mut self) -> Result<Completion, Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let Stage::Prepared(deadline, observed) = &mut self.stage else {
            return Err(Failure::Refused(Error::Conflict));
        };
        let (deadline, observed) = (*deadline, observed.take());
        self.stage = Stage::Done;
        let results = observed
            .map(|observed| {
                crate::sender_authentication::Results::new(
                    &self.admission,
                    observed,
                    &self.ehlo,
                    &self.reverse,
                )
            })
            .transpose()
            .map_err(Failure::Refused)?;
        charge(
            &self.backend.clock,
            &mut self.meter,
            Charge {
                io_bytes: self.recipients.len() as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        let recipients = ReceiptRecipients::decode(&self.recipients)
            .map_err(|_| Failure::Refused(Error::Invalid))?;
        let mut targets =
            td_alloc::with_capacity_in(&self.admission, self.account_recipients.len())
                .map_err(|_| Failure::Refused(Error::Capacity))?;
        for (account, encoded) in &self.account_recipients {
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
        let original = Deadline::after(crate::ports::Tick(0), self.meter.deadline().tick().0)
            .map_err(Failure::Refused)?;
        let result = self.backend.with_session(
            deadline.min(original),
            &mut self.meter,
            |session, cap, meter| {
                self.backend.owner.create_fanout_inner(
                    owner::DeliveryWork {
                        admission: &self.admission,
                        meter,
                    },
                    &targets,
                    &Message {
                        bytes: &self.bytes,
                        hostname: &self.hostname,
                        extended: self.extended,
                        header_bytes: self.header_bytes,
                        received_at: self.received_at,
                        receipt: SmtpReceipt {
                            peer: self.peer,
                            gateway: None,
                            tls: self.tls,
                            ehlo: &self.ehlo,
                            reverse_path: &self.reverse,
                            recipients,
                        },
                    },
                    cap,
                    Some(session),
                    results,
                )
            },
        );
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
fn copy(admission: &td_alloc::Alloc, value: &str) -> Result<String, Failure> {
    td_alloc::string_in(admission, value).map_err(|_| Failure::Refused(Error::Capacity))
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
