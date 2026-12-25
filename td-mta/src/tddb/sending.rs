//! Handing a message in to be sent, and filing it as sent.
use super::{
    blobs::{self, Found},
    change::{Calls, Changes, Id, Plan},
    emails::{memberships, with_capacity, Ids, Pair},
    publish::Content,
    service::{capacity, id, sequence_within},
    view::Body,
    RoleSocket,
};
use crate::{
    admission::work::{Charge, Meter, Stop},
    email_mutation::UpdateResult,
    format::{row::MAX_RECIPIENTS, Sequence},
    identity_catalog::Catalog,
    ids::{BlobId, EmailId, IdentityId, MailboxId, SubmissionId},
    jmap_request::dispatch::{SubmissionCreated, SubmissionCreator, SubmissionFiler},
    ports::{Clock, CommitFailure, Error},
    storage::{
        body, http_submissions as handing, read::Error as ReadError,
        submission_input::Error as InputError, submissions,
    },
    store_fs::{EmailResults, EmailUpdateCompletion, FilingRequest, UploadError},
    submission_freeze::{self, Output},
};
use td_alloc::BudgetVec;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, known, singleton},
    write::Writer,
};

/// The most recipients one call takes.
const RECIPIENTS: usize = 256;

/// How an account sends.
pub struct Sending<'a> {
    /// What its devices are shown of its identities.
    pub catalog: &'a Catalog,
    /// The address of each identity it may send as.
    pub identities: &'a [(IdentityId, &'a str)],
    /// The profile that takes what it hands in.
    pub profile: &'a str,
    /// The route to the smart host, and the host that name stands for now.
    pub route: &'a str,
    pub destination: [u8; 32],
}

fn refused(error: Error) -> handing::Error {
    match error {
        Error::Quota => handing::Error::Publication(submissions::Error::Quota),
        Error::Conflict => handing::Error::Publication(submissions::Error::State),
        error => handing::Error::Admission(error),
    }
}

fn unfit(error: InputError) -> handing::Error {
    handing::Error::Input(error)
}

/// The answer if there is no such message, or no longer.
fn missing() -> handing::Error {
    unfit(InputError::Read(ReadError::Body(body::Error::Missing)))
}

/// A message as stored.
struct Source {
    blob: BlobId,
    thread: Id,
}

struct Submit<'a> {
    source: Option<Source>,
    content: Content<'a>,
    message: &'a Output,
    sending: &'a Sending<'a>,
    submission: Id,
    blob: Id,
    email: EmailId,
    identity: IdentityId,
    caps: [u64; 4],
}

impl Plan for Submit<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let submission = Value::Bytes(&self.submission);
        let mut first = 0;
        for addresses in self.message.recipients.chunks(RECIPIENTS) {
            for address in addresses {
                calls.item(Value::Text(address))?;
            }
            calls.add("recipients_add", &[submission, Value::Uint(first)])?;
            first += addresses.len() as u64;
        }
        let [body, count, queue, submissions] = self.caps.map(Value::Uint);
        calls.add(
            "submission_publish",
            &[
                submission,
                Value::Bytes(self.email.as_bytes()),
                Value::Bytes(&source.thread),
                Value::Bytes(self.identity.as_bytes()),
                Value::Bytes(&self.blob),
                calls.content()?,
                Value::Uint(self.content.bytes.len() as u64),
                Value::Bytes(&self.content.digest),
                Value::Text(&self.message.reverse_path),
                Value::Text(self.sending.profile),
                Value::Text(self.sending.route),
                Value::Bytes(&self.sending.destination),
                body,
                count,
                queue,
                submissions,
            ],
        )
    }
}

impl SubmissionCreator for Changes<'_> {
    fn recipient_maximum(&self) -> usize {
        self.limits.smtp_recipients.min(MAX_RECIPIENTS as usize)
    }

    fn create(
        &self,
        input: handing::Input,
        meter: &mut Meter,
    ) -> Result<SubmissionCreated, handing::Error> {
        self.allow(input.account, input.device)?;
        let sending = self.sending.ok_or(Error::Forbidden)?;
        let mut identities = sending.identities.iter();
        let (_, from) = identities
            .find(|(identity, _)| *identity == input.identity)
            .ok_or(unfit(InputError::Identity))?;
        let message = self.freeze(input.email, from, meter)?;
        let content = Content::of(&message.bytes)?;
        self.charge(
            meter,
            content.bytes.len() as u64,
            message.recipients.len() as u64,
        )?;
        let (submission, blob) = (self.random()?, self.random()?);
        let quotas = self.service.quotas;
        let expected = input
            .expected
            .map(|(epoch, sequence)| (epoch, Sequence::from_u64(sequence)));
        let done = self
            .apply(expected, Some(content), |db, last| {
                Ok(Submit {
                    source: self.source(db, last, input.email)?,
                    content,
                    message: &message,
                    sending,
                    submission,
                    blob,
                    email: input.email,
                    identity: input.identity,
                    caps: [
                        quotas.body_bytes,
                        quotas.blob_count,
                        quotas.queue_bytes,
                        quotas.queue_submissions,
                    ],
                })
            })
            .map_err(refused)?;
        if done.plan.source.is_none() {
            return Err(missing());
        }
        match done.outcome {
            Ok(next) => Ok(SubmissionCreated {
                submission: SubmissionId::from_bytes(submission),
                email: input.email,
                old_sequence: done.before.number(),
                new_sequence: next.number(),
            }),
            Err(CommitFailure::Indeterminate(_)) => Err(handing::Error::Publication(
                submissions::Error::Indeterminate,
            )),
            Err(CommitFailure::Rejected(error)) => Err(refused(error)),
        }
    }
}

impl Changes<'_> {
    fn charge(&self, meter: &mut Meter, bytes: u64, records: u64) -> Result<(), Error> {
        let charge = Charge {
            io_bytes: bytes,
            records: records + 1,
            ..Charge::default()
        };
        let now = self.clock.sample()?.monotonic;
        meter.charge(now, charge).map_err(|stop| match stop {
            Stop::Deadline => Error::Deadline,
            _ => Error::Capacity,
        })
    }

    fn source(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        last: u64,
        email: EmailId,
    ) -> Result<Option<Source>, snapshot::Error> {
        let args = [self.account.as_bytes(), email.as_bytes()];
        let args = args.map(|id| Arg::Value(Value::Bytes(id)));
        singleton(db, "submission_source", &args, |row| {
            sequence_within(row, 2, last)?;
            Ok(Source {
                blob: BlobId::from_bytes(id(row, 0)?),
                thread: id(row, 1)?,
            })
        })
    }

    /// The copy of `email` that is sent as `from`, and to whom.
    fn freeze(
        &self,
        email: EmailId,
        from: &str,
        meter: &mut Meter,
    ) -> Result<Output, handing::Error> {
        let budget = self.service.budget;
        let maximum = blobs::MAX_BYTES.min(self.limits.message_bytes as u64);
        let now = self.clock.sample()?.utc_ms;
        let bytes = self.read(|db, last| {
            let Some(source) = self.source(db, last, email)? else {
                return Ok(Err(missing()));
            };
            let reader = (self.account, self.device);
            let found: Found = blobs::find(db, reader, last, source.blob, now)?
                .ok_or(snapshot::Error::Integrity)?;
            let length = found.row.length;
            if length > maximum {
                return Ok(Err(unfit(InputError::Capacity)));
            }
            if let Err(error) = self.charge(meter, length, 0) {
                return Ok(Err(error.into()));
            }
            Ok(Ok(found.read(db, budget)?))
        })??;
        let mut body = Body {
            bytes: &bytes,
            end: self.job,
        };
        let limits = submission_freeze::Limits {
            header_maximum: self.limits.header_bytes,
            recipient_maximum: self.recipient_maximum(),
            maximum: usize::try_from(maximum).map_err(|_| Error::Capacity)?,
        };
        submission_freeze::freeze(budget, &mut body, from, limits, self.clock, meter)
            .map_err(|error| unfit(error.into()))
    }
}

/// A message sent stops being a draft and may move from one folder to
/// another, whatever else it is in.
struct Filing {
    email: Id,
    result: UpdateResult,
    draft: bool,
    /// The folder it leaves.
    left: Option<Id>,
    /// The folder it enters, if it is not there already.
    entered: Option<Id>,
    /// Every folder that changes.
    folders: Vec<Id>,
}

impl SubmissionFiler for Changes<'_> {
    fn file(
        &self,
        input: FilingRequest,
        _: &mut Meter,
    ) -> Result<EmailUpdateCompletion, UploadError> {
        self.allow(input.account, input.device)?;
        if input.movement.is_some_and(|(from, to)| from == to) {
            return Err(Error::Invalid.into());
        }
        let done = self.apply(None, None, |db, last| {
            self.filing(db, last, *input.email.as_bytes(), input.movement)
        })?;
        Ok(EmailUpdateCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            results: EmailResults::updates(&[done.plan.result])?,
            admission_stopped: false,
        })
    }
}

impl Changes<'_> {
    fn filing(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        last: u64,
        email: Id,
        movement: Option<(MailboxId, MailboxId)>,
    ) -> Result<Filing, snapshot::Error> {
        let (budget, account) = (self.service.budget, self.account);
        let nothing = |result| Filing {
            email,
            result,
            draft: false,
            left: None,
            entered: None,
            folders: Vec::new(),
        };
        let one = Ids::new(budget, 1, std::iter::once(&email))?;
        let mut held: BudgetVec<Pair> = BudgetVec::new(budget).map_err(capacity)?;
        memberships(db, account, last, &one, &mut held)?;
        // Every message is in a folder.
        if held.is_empty() {
            return Ok(nothing(UpdateResult::NotFound));
        }
        let (mut draft, mut seen) = (false, false);
        let args = [account.as_bytes(), &email].map(|id| Arg::Value(Value::Bytes(id)));
        known(db, "filing_keywords", &args, (2, 1), |row| {
            sequence_within(row, 1, last)?;
            let keyword = row.get(0);
            draft |= keyword == Some(Value::Text("$draft"));
            seen |= keyword == Some(Value::Text("$seen"));
            Ok(())
        })?;
        let mut filing = nothing(UpdateResult::Updated);
        filing.draft = draft;
        filing.folders = with_capacity(budget, held.len() + 1)?;
        // It counts as unread once it is no draft.
        if draft && !seen {
            filing
                .folders
                .extend(held.iter().map(|(_, folder)| *folder));
        }
        if let Some((from, to)) = movement {
            let (from, to) = (*from.as_bytes(), *to.as_bytes());
            let target = Ids::new(budget, 1, std::iter::once(&to))?;
            let mut exists = false;
            target.query(db, "mailbox_rows", account, (1, 1), |row| {
                sequence_within(row, 6, last)?;
                exists = true;
                Ok(())
            })?;
            let within = |folder: &Id| held.iter().any(|(_, held)| held == folder);
            if !exists || !within(&from) {
                return Ok(nothing(UpdateResult::InvalidMailbox));
            }
            filing.left = Some(from);
            if filing.folders.is_empty() {
                filing.folders.push(from);
            }
            if !within(&to) {
                filing.entered = Some(to);
                filing.folders.push(to);
            }
        }
        filing.folders.sort_unstable();
        Ok(filing)
    }
}

impl Plan for Filing {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if !self.draft && self.left.is_none() {
            return Ok(());
        }
        calls.id(&self.email)?;
        calls.add_ids("emails_touch", None)?;
        for (name, folder) in [
            ("memberships_remove", &self.left),
            ("memberships_add", &self.entered),
        ] {
            if let Some(folder) = folder {
                calls.id(&self.email)?;
                calls.add_ids(name, Some(Value::Bytes(folder)))?;
            }
        }
        if self.draft {
            calls.id(&self.email)?;
            calls.add_ids("keywords_remove", Some(Value::Text("$draft")))?;
        }
        for folder in &self.folders {
            calls.id(folder)?;
        }
        calls.add_ids("mailboxes_touch", Some(Value::Uint(1)))?;
        Ok(())
    }
}
