//! Received mail: each message becomes durable in one transaction for all
//! its accounts, before the sender is told so.
use super::{
    publish::{refusal, until, upload, Stop},
    service::{id, role_mailbox, sequence, sequence_within, uint, Service},
    RoleSocket,
};
use crate::{
    admission::{
        work::{Charge, Meter},
        WorkLimits,
    },
    clock::RuntimeClock,
    format::{row::ReceiptRecipients, Sequence},
    ids::{AccountId, BlobId, EmailId, MailboxId, ThreadId},
    limits::MIB,
    ports::{Commit, CommitFailure, Deadline, Error},
    quota_notice,
    receiving_data::{self, Content},
    receiving_input::Message,
    sender_authentication::Results,
    smtp_admission::{charge, Admissions, Window},
    smtp_ingress::{Ingress, Publication},
    smtp_storage::{Begin, Commits, Completion, Failure, Job, Recipient, Storage},
};
use std::{net::IpAddr, sync::Arc, time::Instant};
use td_alloc::Alloc;
use td_crypto::{Crypto, Digest, Entropy, Provider, SystemEntropy};
use td_db_client::{
    wire::{AbortReason, Arg, CallIn, BLOB_DATA_MAX},
    Transport,
};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, known, singleton},
    write::{Failure as Refused, Role, Writer},
};

/// The most folders an account has.
const MAX_MAILBOXES: usize = 256;

/// What one message may bring and use.
#[derive(Clone, Copy)]
pub struct Limits {
    pub message_bytes: usize,
    pub header_bytes: usize,
    pub recipients: usize,
    pub work: WorkLimits,
}

pub struct Backend<'a> {
    service: Service<'a>,
    accounts: &'a [AccountId],
    limits: Limits,
    clock: Arc<RuntimeClock>,
    generation: u64,
    admitted: Admissions,
}

impl<'a> Backend<'a> {
    /// `generation` names the TLS and policy generation the connection
    /// owner has pinned, not the selected configuration's.
    pub fn new(
        service: Service<'a>,
        accounts: &'a [AccountId],
        limits: Limits,
        clock: Arc<RuntimeClock>,
        generation: u64,
    ) -> Result<Self, Error> {
        if generation == 0 || accounts.is_empty() {
            return Err(Error::Invalid);
        }
        Ok(Self {
            service,
            accounts,
            limits,
            clock,
            generation,
            admitted: Admissions::new(),
        })
    }

    fn connect(
        &self,
        deadline: Deadline,
        entropy: &mut SystemEntropy,
    ) -> Result<Writer<'a, RoleSocket>, Error> {
        let job = self.clock.deadline_instant(deadline)?;
        self.service.connect(Role::Receive, job, entropy)
    }

    /// Whether the store can take a message for each of `accounts` now.
    fn check(
        &self,
        accounts: impl Iterator<Item = AccountId>,
        deadline: Deadline,
        entropy: &mut SystemEntropy,
    ) -> Result<(), Error> {
        let mut db = self.connect(deadline, entropy)?;
        self.service.read(&mut db, |db| {
            for account in accounts {
                inbox(db, account)?;
            }
            Ok(())
        })
    }

    fn deliver(&self, publication: Publication<'_>) -> Result<Completion, Failure> {
        let Publication {
            admission,
            meter,
            message,
            accounts,
            results,
            deadline,
        } = publication;
        let mut entropy = SystemEntropy::try_new().map_err(|e| Failure::Refused(e.into()))?;
        let mut ids = [[0; 16]; 4];
        for id in &mut ids {
            entropy
                .fill(id)
                .map_err(|e| Failure::Refused(Error::from(e)))?;
        }
        let [email, blob, thread, folder] = ids;
        let content = receiving_data::content(
            admission,
            self.limits.message_bytes,
            &message,
            EmailId::from_bytes(email),
            self.clock.as_ref(),
            meter,
            results.as_ref(),
        )
        .map_err(|error| match error {
            receiving_data::Error::HeaderLimit => Failure::HeaderLimit,
            receiving_data::Error::Input(error) => Failure::Refused(error),
            receiving_data::Error::Capacity => Failure::Refused(Error::Capacity),
            receiving_data::Error::Integrity => Failure::Refused(Error::Corrupt),
        })?;
        let mut hash = Provider.sha256().map_err(|e| Failure::Refused(e.into()))?;
        for part in content.bytes.chunks(BLOB_DATA_MAX) {
            self.charge(meter, part.len())?;
            hash.update(part).map_err(|e| Failure::Refused(e.into()))?;
        }
        let delivery = Delivery {
            backend: self,
            admission,
            job: self
                .clock
                .deadline_instant(deadline)
                .map_err(Failure::Refused)?,
            message: &message,
            content: &content,
            digest: hash.finish().map_err(|e| Failure::Refused(e.into()))?,
            targets: targets(admission, accounts)?,
            results: results.as_ref(),
            email,
            blob: BlobId::from_bytes(blob),
            thread: ThreadId::from_bytes(thread),
            folder: MailboxId::from_bytes(folder),
        };
        loop {
            match delivery.attempt(meter, &mut entropy) {
                Ok(commits) => return Ok(Completion::of(Ok(commits))),
                Err(Stop::Again) => {}
                Err(Stop::Unknown) => {
                    return Ok(Completion::of(Err(CommitFailure::Indeterminate(
                        Error::Busy,
                    ))))
                }
                Err(Stop::Refused(error)) => return Err(Failure::Refused(error)),
            }
        }
    }

    fn charge(&self, meter: &mut Meter, bytes: usize) -> Result<(), Failure> {
        charge(
            &self.clock,
            meter,
            Charge {
                io_bytes: bytes as u64,
                records: 1,
                ..Charge::default()
            },
        )
    }
}

impl Completion {
    fn of(outcome: Result<Commits, CommitFailure>) -> Self {
        Self {
            outcome,
            stop: false,
        }
    }
}

pub struct Incoming<'a, 'b> {
    backend: &'a Backend<'b>,
    ingress: Ingress<'a>,
}

impl<'b> Storage for Backend<'b> {
    type Job<'a>
        = Incoming<'a, 'b>
    where
        Self: 'a;

    fn capacity(&self) -> u64 {
        self.limits.message_bytes.min(32 * MIB) as u64
    }

    fn stopped(&self) -> bool {
        false
    }

    fn ready(&self, account: AccountId, deadline: Deadline) -> Result<(), Error> {
        if !self.accounts.contains(&account) {
            return Err(Error::Forbidden);
        }
        let mut entropy = SystemEntropy::try_new()?;
        self.check(self.accounts.iter().copied(), deadline, &mut entropy)
    }

    fn recipient(
        &self,
        account: AccountId,
        declared_bytes: Option<u64>,
        deadline: Deadline,
    ) -> Result<Recipient, Failure> {
        let answer = || {
            if !self.accounts.contains(&account) {
                return Err(Error::Forbidden);
            }
            let mut entropy = SystemEntropy::try_new()?;
            let mut db = self.connect(deadline, &mut entropy)?;
            self.service.read(&mut db, |db| {
                let sequence = sequence(db, account)?;
                if role_mailbox(db, account, sequence, "inbox")?.is_none() {
                    return Ok(Recipient::Unavailable);
                }
                let cap = self.service.quotas.body_bytes;
                // A message without SIZE still needs room for one byte.
                let bytes = declared_bytes.unwrap_or(1).max(1);
                Ok(if room(db, &self.service, account, bytes)? {
                    Recipient::Accepted
                } else if declared_bytes.is_some_and(|declared| declared > cap) {
                    Recipient::ExceedsQuota
                } else {
                    Recipient::Full
                })
            })
        };
        answer().map_err(Failure::Refused)
    }

    fn begin(
        &self,
        input: Begin<'_, '_>,
        random: &mut SystemEntropy,
    ) -> Result<Self::Job<'_>, Failure> {
        let window = Window {
            generation: self.generation,
            clock: &self.clock,
            capacity: self.capacity(),
            header: self.limits.header_bytes,
            recipients: self.limits.recipients,
            work: self.limits.work,
        };
        let deadline = input.deadline;
        let mut ingress = Ingress::open(window, &self.admitted, &self.clock, input, |account| {
            self.accounts.contains(&account)
        })?;
        let (accounts, _) = ingress.admission();
        self.check(accounts, deadline, random)
            .map_err(Failure::Refused)?;
        ingress.admit()?;
        Ok(Incoming {
            backend: self,
            ingress,
        })
    }
}

impl Job for Incoming<'_, '_> {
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
        self.backend.deliver(self.ingress.publication()?)
    }
}

struct Target<'a> {
    account: AccountId,
    recipients: Vec<Value<'a>>,
}

fn targets<'a>(
    admission: &Alloc,
    accounts: &'a [(AccountId, Vec<u8>)],
) -> Result<Vec<Target<'a>>, Failure> {
    let capacity = |_| Failure::Refused(Error::Capacity);
    let invalid = |_| Failure::Refused(Error::Invalid);
    let mut targets = td_alloc::with_capacity_in(admission, accounts.len()).map_err(capacity)?;
    for (account, encoded) in accounts {
        let list = ReceiptRecipients::decode(encoded).map_err(invalid)?;
        let mut recipients =
            td_alloc::with_capacity_in(admission, list.count() as usize).map_err(capacity)?;
        for address in list.iter().map_err(invalid)? {
            recipients.push(Value::Text(address.map_err(invalid)?));
        }
        targets.push(Target {
            account: *account,
            recipients,
        });
    }
    Ok(targets)
}

/// Where one account keeps the message, or the notice that it has no room for
/// it, as one snapshot showed it.
struct Place {
    old: u64,
    mailbox: MailboxId,
    /// The name of the Junk folder to create as `mailbox`.
    junk: Option<String>,
    /// The thread it joins, or none to start one.
    thread: Option<ThreadId>,
    full: bool,
}

/// What a full account gets in place of the message: the uploaded text.
struct Notice {
    message_id: String,
    bytes: u64,
    digest: [u8; 32],
    body: [u8; 32],
}

/// One message, ready to be stored.
struct Delivery<'a> {
    backend: &'a Backend<'a>,
    admission: &'a Alloc,
    job: Instant,
    message: &'a Message<'a>,
    content: &'a Content,
    digest: [u8; 32],
    targets: Vec<Target<'a>>,
    results: Option<&'a Results>,
    email: [u8; 16],
    blob: BlobId,
    /// The thread and the Junk folder an account creates if it needs to.
    thread: ThreadId,
    folder: MailboxId,
}

impl Delivery<'_> {
    /// Store the message over one connection. An account that changes
    /// between the read and the write makes both start over.
    fn attempt(&self, meter: &mut Meter, entropy: &mut SystemEntropy) -> Result<Commits, Stop> {
        let service = &self.backend.service;
        let mut db = service.connect(Role::Receive, self.job, entropy)?;
        let mut body = None;
        let mut notice = None;
        loop {
            let places = service.read(&mut db, |db| self.places(db))?;
            if places.iter().all(|place| place.full) {
                return Err(Error::Quota.into());
            }
            // The store takes them once, and only for somebody who has room.
            let content = (self.content.bytes.as_slice(), &self.digest);
            let handle = match body {
                Some(handle) => handle,
                None => self.upload(&mut db, meter, content)?,
            };
            body = Some(handle);
            if notice.is_none() && places.iter().any(|place| place.full) {
                notice = Some(self.notice(&mut db, meter)?);
            }
            match self.write(&mut db, &places, &handle, notice.as_ref())? {
                Ok(()) => return self.commits(&places),
                Err(Refused::Aborted {
                    reason: AbortReason::Constraint(abort::STALE),
                    ..
                }) => {}
                Err(Refused::Unknown { pending, .. }) => {
                    drop(db);
                    service.settle(&pending, self.job, entropy)?;
                    return self.commits(&places);
                }
                Err(error) => return Err(refusal(error).into()),
            }
        }
    }

    fn commits(&self, places: &[Place]) -> Result<Commits, Stop> {
        let commits = |full| {
            let own = self.targets.iter().zip(places);
            let own = own.filter(move |(_, place)| place.full == full);
            own.map(|(target, place)| Commit {
                account: target.account,
                epoch: self.backend.service.epoch,
                // The transaction required `old` to be below the last number.
                sequence: Sequence::from_u64(place.old.saturating_add(1)),
            })
        };
        Commits::with_notices(commits(false), commits(true)).map_err(|_| Stop::Unknown)
    }

    fn upload<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
        meter: &mut Meter,
        body: (&[u8], &[u8; 32]),
    ) -> Result<[u8; 32], Stop> {
        Ok(upload(db, body, self.job, |part| {
            self.backend
                .charge(meter, part.len())
                .map_err(|error| match error {
                    Failure::Refused(error) => error,
                    _ => Error::Invalid,
                })
        })?)
    }

    /// Upload the notice. All full accounts share its text, as one connection
    /// may hold only two uploads, so it names no recipient.
    fn notice<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
        meter: &mut Meter,
    ) -> Result<Notice, Stop> {
        let (mut text, mut id) = ([0; quota_notice::COMPACT_TEXT], [0; 64]);
        let sender = self.message.receipt.reverse_path;
        let length = self.message.bytes.len() as u64;
        let text = quota_notice::refused_text(&mut text, sender, std::iter::empty(), length)?;
        let id = quota_notice::message_id(EmailId::from_bytes(self.email), &mut id)?;
        let mut bytes = Vec::new();
        quota_notice::render(
            text,
            id,
            self.message.received_at,
            quota_notice::COMPACT_MESSAGE,
            self.backend.clock.as_ref(),
            meter,
            |part| {
                td_alloc::extend_from_slice_in(self.admission, &mut bytes, part)
                    .map_err(|_| Error::Capacity)
            },
        )?;
        let mut hash = Provider.sha256().map_err(Error::from)?;
        hash.update(&bytes).map_err(Error::from)?;
        let digest = hash.finish().map_err(Error::from)?;
        Ok(Notice {
            message_id: td_alloc::string_in(self.admission, id)?,
            bytes: bytes.len() as u64,
            digest,
            body: self.upload(db, meter, (&bytes, &digest))?,
        })
    }

    fn places<T: Transport>(&self, db: &mut Writer<'_, T>) -> Result<Vec<Place>, snapshot::Error> {
        let capacity = |_| snapshot::Error::Capacity;
        let mut places =
            td_alloc::with_capacity_in(self.admission, self.targets.len()).map_err(capacity)?;
        for Target { account, .. } in &self.targets {
            let size = self.content.bytes.len() as u64;
            let (old, inbox) = inbox(db, *account)?;
            if !room(db, &self.backend.service, *account, size)? {
                places.push(Place {
                    old,
                    mailbox: inbox,
                    junk: None,
                    thread: None,
                    full: true,
                });
                continue;
            }
            let (mailbox, junk) = if self.results.is_some_and(|r| r.dmarc.junk()) {
                self.junk(db, *account, old, inbox)?
            } else {
                (inbox, None)
            };
            places.push(Place {
                old,
                mailbox,
                junk,
                thread: self.thread(db, *account, old)?,
                full: false,
            });
        }
        Ok(places)
    }

    /// The Junk folder, or the name to create it under. An account that
    /// may not have another folder gets the message in its Inbox.
    fn junk<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
        account: AccountId,
        old: u64,
        inbox: MailboxId,
    ) -> Result<(MailboxId, Option<String>), snapshot::Error> {
        if let Some(junk) = role_mailbox(db, account, old, "junk")? {
            return Ok((junk, None));
        }
        let mut names = JunkNames::default();
        let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
        let most = (MAX_MAILBOXES, 1);
        known(db, "receive_mailbox_names", &args, most, |row| {
            sequence_within(row, 3, old)?;
            match (row.get(1), row.get(2)) {
                (Some(Value::Text(name)), Some(parent)) => {
                    names.see(name, parent.is_null());
                    Ok(())
                }
                _ => Err(snapshot::Error::Integrity),
            }
        })?;
        let name = names
            .free()
            .map(|number| junk_name(self.admission, number))
            .transpose()
            .map_err(|_| snapshot::Error::Capacity)?;
        Ok(match name {
            Some(name) => (self.folder, Some(name)),
            None => (inbox, None),
        })
    }

    /// The thread of the nearest message this one refers to.
    fn thread<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
        account: AccountId,
        old: u64,
    ) -> Result<Option<ThreadId>, snapshot::Error> {
        for anchor in &self.content.anchors {
            let args = [Value::Bytes(account.as_bytes()), Value::Text(anchor)].map(Arg::Value);
            let found = singleton(db, "thread_anchor", &args, |row| {
                for column in 2..=4 {
                    sequence_within(row, column, old)?;
                }
                id(row, 1).map(ThreadId::from_bytes)
            })?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn write<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
        places: &[Place],
        body: &[u8; 32],
        notice: Option<&Notice>,
    ) -> Result<Result<(), Refused>, Stop> {
        use Value::{Blob, Bool, Bytes, Null, Text, Time, Uint};
        fn text(value: Option<&str>) -> Value<'_> {
            value.map_or(Null, Text)
        }
        let count = self.targets.len();
        let service = &self.backend.service;
        let receipt = &self.message.receipt;
        let (email, blob) = (Bytes(&self.email), Bytes(self.blob.as_bytes()));
        let (v4, v6);
        let (family, peer): (u64, &[u8]) = match receipt.peer {
            IpAddr::V4(address) => {
                v4 = address.octets();
                (4, &v4)
            }
            IpAddr::V6(address) => {
                v6 = address.octets();
                (6, &v6)
            }
        };
        let own = Some(self.content.message_id.as_str()).filter(|own| !own.is_empty());

        let mut accounts = td_alloc::with_capacity_in(self.admission, count)?;
        let mut deliver = td_alloc::with_capacity_in(self.admission, count)?;
        let mut noticed = td_alloc::with_capacity_in(self.admission, count)?;
        let quotas = service.quotas;
        // A notice may go over the account's quota by its own size.
        let over = quota_notice::margin(quotas.body_bytes, quotas.blob_count, 1);
        for (target, place) in self.targets.iter().zip(places) {
            let account = Bytes(target.account.as_bytes());
            if place.full {
                let notice = notice.ok_or(Error::Corrupt)?;
                noticed.push(
                    [
                        account,
                        Uint(place.old),
                        Uint(service.selection.generation),
                        Bytes(&service.selection.version),
                        email,
                        Bytes(self.thread.as_bytes()),
                        Bytes(place.mailbox.as_bytes()),
                        blob,
                        Blob(&notice.body),
                        Uint(notice.bytes),
                        Bytes(&notice.digest),
                        Text(&notice.message_id),
                        Uint(over.0),
                        Uint(over.1),
                    ]
                    .map(Arg::Value),
                );
                continue;
            }
            accounts.push(account);
            deliver.push([
                Arg::Value(account),
                Arg::Value(Uint(place.old)),
                Arg::Value(Uint(service.selection.generation)),
                Arg::Value(Bytes(&service.selection.version)),
                Arg::Value(email),
                Arg::Value(Bytes(
                    place.thread.as_ref().unwrap_or(&self.thread).as_bytes(),
                )),
                Arg::Value(Bool(place.thread.is_none())),
                Arg::Value(Bytes(place.mailbox.as_bytes())),
                Arg::Value(text(place.junk.as_deref())),
                Arg::Value(blob),
                Arg::Value(Blob(body)),
                Arg::Value(Uint(self.content.bytes.len() as u64)),
                Arg::Value(Bytes(&self.digest)),
                Arg::Value(Time(self.message.received_at)),
                Arg::Value(Uint(family)),
                Arg::Value(Bytes(peer)),
                Arg::Value(text(receipt.gateway)),
                Arg::Value(Uint(u64::from(receipt.tls.tag()))),
                Arg::Value(Text(receipt.ehlo)),
                Arg::Value(Text(receipt.reverse_path)),
                Arg::Array(&target.recipients),
                Arg::Value(text(own)),
                Arg::Value(Uint(service.quotas.body_bytes)),
                Arg::Value(Uint(service.quotas.blob_count)),
            ]);
        }

        let accounts = Arg::Array(&accounts);
        let checked = self.results.map(|results| {
            let dmarc = &results.dmarc;
            [
                accounts,
                Arg::Value(email),
                Arg::Value(Text(results.spf.as_str())),
                Arg::Value(text(results.spf_domain.as_deref())),
                Arg::Value(Bool(results.spf_helo)),
                Arg::Value(Bool(!results.dkim.incomplete)),
                Arg::Value(Text(dmarc.outcome.as_str())),
                Arg::Value(text(dmarc.author.as_deref())),
                Arg::Value(text(dmarc.policy_domain.as_deref())),
                Arg::Value(text(dmarc.policy.map(|p| p.disposition.as_str()))),
                Arg::Value(dmarc.policy.map_or(Null, |p| Bool(p.strict_spf))),
                Arg::Value(dmarc.policy.map_or(Null, |p| Bool(p.strict_dkim))),
                Arg::Value(text(dmarc.aligned.map(|aligned| aligned.as_str()))),
            ]
        });
        let signed = self.results.map_or(&[][..], |r| &r.dkim.signatures);
        let mut signatures = td_alloc::with_capacity_in(self.admission, signed.len())?;
        for (ordinal, signature) in signed.iter().enumerate() {
            signatures.push([
                accounts,
                Arg::Value(email),
                Arg::Value(Uint(ordinal as u64)),
                Arg::Value(Text(signature.outcome.as_str())),
                Arg::Value(text(signature.algorithm.map(|a| a.as_str()))),
                Arg::Value(text(signature.domain.as_deref())),
                Arg::Value(text(signature.selector.as_deref())),
                Arg::Value(
                    signature
                        .key_bits
                        .map_or(Null, |bits| Uint(u64::from(bits))),
                ),
            ]);
        }

        let mut calls = td_alloc::with_capacity_in(self.admission, count + 1 + signed.len())?;
        for (name, args) in deliver
            .iter()
            .map(|args| ("receive_deliver", args.as_slice()))
            .chain(
                noticed
                    .iter()
                    .map(|args| ("receive_notice", args.as_slice())),
            )
            .chain(
                checked
                    .iter()
                    .map(|args| ("receive_authentication", args.as_slice())),
            )
            .chain(
                signatures
                    .iter()
                    .map(|args| ("receive_signature", args.as_slice())),
            )
        {
            let statement = db.statement(name).ok_or(Error::Corrupt)?;
            calls.push(CallIn { statement, args });
        }
        Ok(db.publish(&calls, until(self.job), |_, _| ()))
    }
}

/// An account's last change and its Inbox.
fn inbox<T: Transport>(
    db: &mut Writer<'_, T>,
    account: AccountId,
) -> Result<(u64, MailboxId), snapshot::Error> {
    let old = sequence(db, account)?;
    let inbox = role_mailbox(db, account, old, "inbox")?.ok_or(snapshot::Error::Integrity)?;
    Ok((old, inbox))
}

/// Whether `account` may hold one more message of `bytes`.
fn room<T: Transport>(
    db: &mut Writer<'_, T>,
    service: &Service<'_>,
    account: AccountId,
    bytes: u64,
) -> Result<bool, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
    let (body, blobs) = singleton(db, "account_usage", &args, |row| {
        Ok((uint(row, 0)?, uint(row, 1)?))
    })?
    .ok_or(snapshot::Error::Integrity)?;
    let below = |used: u64, more, cap| used.checked_add(more).is_some_and(|sum| sum <= cap);
    Ok(below(body, bytes, service.quotas.body_bytes) && below(blobs, 1, service.quotas.blob_count))
}

/// Which of `Junk`, `Junk (2)` and so on an account's top folders use.
struct JunkNames {
    folders: usize,
    used: [bool; MAX_MAILBOXES],
}
impl Default for JunkNames {
    fn default() -> Self {
        Self {
            folders: 0,
            used: [false; MAX_MAILBOXES],
        }
    }
}
impl JunkNames {
    fn see(&mut self, name: &str, top: bool) {
        self.folders += 1;
        let number = junk_number(name).filter(|_| top);
        if let Some(used) = number.and_then(|n| self.used.get_mut(n.checked_sub(1)?)) {
            *used = true;
        }
    }
    /// The first free number, or none when there may be no more folders.
    fn free(&self) -> Option<usize> {
        if self.folders >= MAX_MAILBOXES {
            return None;
        }
        self.used
            .iter()
            .position(|used| !used)
            .map(|index| index + 1)
    }
}

fn junk_name(admission: &Alloc, number: usize) -> Result<String, td_alloc::FormatError> {
    if number == 1 {
        td_alloc::format_in(admission, format_args!("Junk"))
    } else {
        td_alloc::format_in(admission, format_args!("Junk ({number})"))
    }
}

/// The number for which [`junk_name`] writes `name`.
fn junk_number(name: &str) -> Option<usize> {
    if name == "Junk" {
        return Some(1);
    }
    let digits = name.strip_prefix("Junk (")?.strip_suffix(')')?;
    if digits.starts_with(['0', '+']) {
        return None;
    }
    digits.parse().ok().filter(|number| *number > 1)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_new_junk_folder_takes_the_first_free_name() {
        let admission = Alloc::UNLIMITED;
        for number in [1, 2, 10, MAX_MAILBOXES] {
            let name = junk_name(&admission, number).unwrap();
            assert_eq!(junk_number(&name), Some(number));
        }
        for name in ["junk", "Junk (1)", "Junk (02)", "Junk (+2)", "Junk (2) "] {
            assert_eq!(junk_number(name), None, "{name}");
        }
        let mut names = JunkNames::default();
        assert_eq!(names.free(), Some(1));
        names.see("Junk", false);
        assert_eq!(names.free(), Some(1));
        names.see("Junk", true);
        names.see("Junk (3)", true);
        assert_eq!(names.free(), Some(2));
        for _ in 3..MAX_MAILBOXES {
            names.see("Other", true);
        }
        assert_eq!(names.free(), None);
    }
}
