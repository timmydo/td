//! One admitted SMTP message from the start of DATA to its publication,
//! whatever store publishes it.
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    format::row::{ReceiptRecipients, ReceiptTls, SmtpReceipt, MAX_RECEIPT_BYTES},
    ids::AccountId,
    ports::{Clock, Deadline, Error, Tick},
    receiving_input::Message,
    sender_authentication::{Observed, Results},
    smtp_admission::{charge, encode_envelope, groups, Accepted, Admissions, Permit, Window},
    smtp_storage::{Begin, Failure},
};
use std::net::IpAddr;

/// The bytes of a message that count as one record of work.
const TURN_BYTES: usize = 64 * 1024;

enum Stage {
    Writing,
    Prepared(Deadline, Option<Observed>),
    Done,
}

pub(crate) struct Ingress<'a> {
    admission: td_alloc::Alloc,
    clock: &'a RuntimeClock,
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
    accounts: Vec<(AccountId, Vec<u8>)>,
    peer: IpAddr,
    tls: ReceiptTls,
    extended: bool,
    header_bytes: usize,
    received_at: i64,
    // Release capacity after this job's resident allocations have been dropped.
    _permit: Permit<'a>,
}

/// What a store needs to publish the message, once.
pub(crate) struct Publication<'a> {
    pub admission: &'a td_alloc::Alloc,
    pub meter: &'a mut Meter,
    pub message: Message<'a>,
    /// Each account with its own recipients, encoded.
    pub accounts: &'a [(AccountId, Vec<u8>)],
    pub results: Option<Results>,
    pub deadline: Deadline,
}

impl<'a> Ingress<'a> {
    /// Take a place and reserve all memory the message may need.
    pub fn open(
        window: Window<'_>,
        slots: &'a Admissions,
        clock: &'a RuntimeClock,
        input: Begin<'_, '_>,
        bound: impl Fn(AccountId) -> bool,
    ) -> Result<Self, Failure> {
        let Accepted {
            permit,
            settings,
            envelope,
            extended,
            maximum,
            meter,
        } = window.start(slots, &input, bound)?;
        let admission = input.admission;
        let bytes = td_alloc::with_capacity_in(&admission, maximum)
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        let mut recipients = td_alloc::with_capacity_in(&admission, MAX_RECEIPT_BYTES)
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        recipients.resize(MAX_RECEIPT_BYTES, 0);
        let mut addresses = td_alloc::with_capacity_in(&admission, envelope.recipients.len())
            .map_err(|_| Failure::Refused(Error::Capacity))?;
        addresses.resize(envelope.recipients.len(), "");
        let length = encode_envelope(envelope, &mut addresses, &mut recipients)?;
        recipients.truncate(length);
        let mut accounts =
            td_alloc::with_capacity_in(&admission, crate::config::identities::MAX_ACCOUNTS)
                .map_err(|_| Failure::Refused(Error::Capacity))?;
        groups(envelope, &mut addresses, |account, group| {
            let mut encoded = td_alloc::with_capacity_in(&admission, MAX_RECEIPT_BYTES)
                .map_err(|_| Failure::Refused(Error::Capacity))?;
            encoded.resize(MAX_RECEIPT_BYTES, 0);
            let length = ReceiptRecipients::encode(group, &mut encoded)
                .map_err(|_| Failure::Refused(Error::Invalid))?
                .encoded()
                .len();
            encoded.truncate(length);
            accounts.push((account, encoded));
            Ok(())
        })?;
        Ok(Self {
            clock,
            meter,
            deadline: input.deadline,
            stage: Stage::Writing,
            failure: None,
            bytes,
            maximum,
            hostname: copy(&admission, settings.hostname)?,
            ehlo: copy(&admission, &envelope.ehlo)?,
            reverse: copy(&admission, &envelope.reverse_path)?,
            admission,
            recipients,
            accounts,
            peer: input.peer,
            tls: input.tls,
            extended,
            header_bytes: input.header_bytes,
            received_at: 0,
            _permit: permit,
        })
    }

    /// The accounts the store has to be ready for, and the work it may use
    /// to find out.
    pub fn admission(&mut self) -> (impl ExactSizeIterator<Item = AccountId> + '_, &mut Meter) {
        (
            self.accounts.iter().map(|(account, _)| *account),
            &mut self.meter,
        )
    }
    /// The store can take the message: it counts as received from now on.
    pub fn admit(&mut self) -> Result<(), Failure> {
        let time = self.clock.sample().map_err(Failure::Refused)?;
        charge(self.clock, &mut self.meter, Charge::default())?;
        self.received_at = time.utc_ms;
        Ok(())
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.append(bytes);
        self.failure = result.err();
        result
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        if !matches!(self.stage, Stage::Writing) || bytes.len() > 1000 || bytes.is_empty() {
            return Err(Failure::Refused(Error::Invalid));
        }
        let known = self.bytes.len();
        let Some(length) = known
            .checked_add(bytes.len())
            .filter(|length| *length <= self.maximum)
        else {
            return Err(Failure::Refused(Error::Quota));
        };
        charge(
            self.clock,
            &mut self.meter,
            Charge {
                io_bytes: bytes.len() as u64,
                // Lines may be as short as their sender likes.
                records: (length / TURN_BYTES - known / TURN_BYTES) as u64,
                ..Charge::default()
            },
        )?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
    pub fn dkim_input(&self) -> Option<&[u8]> {
        (self.failure.is_none() && matches!(self.stage, Stage::Writing))
            .then_some(self.bytes.as_slice())
    }

    pub fn prepare(
        &mut self,
        deadline: Deadline,
        observed: Option<Observed>,
    ) -> Result<(), Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if !matches!(self.stage, Stage::Writing) {
            return Err(Failure::Refused(Error::Conflict));
        }
        let deadline = deadline.min(self.deadline);
        if deadline.expired(self.clock.monotonic().map_err(Failure::Refused)?) {
            self.failure = Some(Failure::Refused(Error::Deadline));
            return Err(Failure::Refused(Error::Deadline));
        }
        charge(self.clock, &mut self.meter, Charge::default())?;
        self.stage = Stage::Prepared(deadline, observed);
        Ok(())
    }

    pub fn publication(&mut self) -> Result<Publication<'_>, Failure> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let Stage::Prepared(deadline, observed) = &mut self.stage else {
            return Err(Failure::Refused(Error::Conflict));
        };
        let (deadline, observed) = (*deadline, observed.take());
        self.stage = Stage::Done;
        let results = observed
            .map(|observed| Results::new(&self.admission, observed, &self.ehlo, &self.reverse))
            .transpose()
            .map_err(Failure::Refused)?;
        charge(
            self.clock,
            &mut self.meter,
            Charge {
                io_bytes: self.recipients.len() as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        let recipients = ReceiptRecipients::decode(&self.recipients)
            .map_err(|_| Failure::Refused(Error::Invalid))?;
        let original =
            Deadline::after(Tick(0), self.meter.deadline().tick().0).map_err(Failure::Refused)?;
        Ok(Publication {
            admission: &self.admission,
            meter: &mut self.meter,
            message: Message {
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
            accounts: &self.accounts,
            results,
            deadline: deadline.min(original),
        })
    }
}

fn copy(admission: &td_alloc::Alloc, value: &str) -> Result<String, Failure> {
    td_alloc::string_in(admission, value).map_err(|_| Failure::Refused(Error::Capacity))
}
