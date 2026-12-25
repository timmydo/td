//! Drafts: a message composed here, with what a device uploaded attached.
use super::{
    blobs::{self, Found, MAX_BYTES},
    change::{Calls, Changes, Id, Plan},
    emails::with_capacity,
    publish::Content,
    service::{sequence_within, thread},
};
use crate::{
    admission::{
        logical,
        work::{Charge, Meter, Stop},
    },
    compose_text::Attachment,
    draft_compose,
    draft_input::{self, Draft},
    ids::{BlobId, EmailId, MailboxId, ThreadId},
    jmap_request::dispatch::{DraftCreator, DraftError, DraftInput},
    ports::{Clock, Deadline, Error},
    receiving_data,
    store_fs::{DraftCompletion, UploadError},
};
use td_alloc::Buffer;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot::singleton;

const ATTACHMENTS: DraftError = DraftError::Input(draft_input::Error::Property("attachments"));
const FOLDER: DraftError = DraftError::Input(draft_input::Error::Property("mailboxIds"));

/// How long the store may take over one draft.
const CREATE_MS: u64 = 10_000;

fn store(error: Error) -> DraftError {
    DraftError::Store(match error {
        // A size limit is all `Quota` means before the draft is stored.
        Error::Quota => UploadError::Ledger(logical::Error::Full),
        error => error.into(),
    })
}

struct Create<'a> {
    content: Content<'a>,
    message_id: &'a str,
    email: Id,
    blob: Id,
    thread: Id,
    new_thread: bool,
    mailbox: MailboxId,
    /// Whether the account has the folder.
    found: bool,
    attached: &'a [draft_input::Attachment<'a>],
    device: Id,
    caps: [u64; 2],
}

impl Plan for Create<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if !self.found {
            return Ok(());
        }
        for attached in self.attached {
            calls.id(attached.blob.as_bytes())?;
        }
        calls.add_ids("draft_attachments", Some(Value::Bytes(&self.device)))?;
        let [body, count] = self.caps.map(Value::Uint);
        calls.add(
            "draft_create",
            &[
                Value::Bytes(&self.email),
                Value::Bytes(&self.thread),
                Value::Bool(self.new_thread),
                Value::Bytes(self.mailbox.as_bytes()),
                Value::Bytes(&self.blob),
                calls.content()?,
                Value::Uint(self.content.bytes.len() as u64),
                Value::Bytes(&self.content.digest),
                Value::Text(self.message_id),
                body,
                count,
            ],
        )
    }
}

impl DraftCreator for Changes<'_> {
    fn create_draft(
        &self,
        input: DraftInput<'_>,
        meter: &mut Meter,
    ) -> Result<DraftCompletion, DraftError> {
        self.allow(input.account, input.device).map_err(store)?;
        let now = self.clock.sample().map_err(store)?.monotonic;
        let until = Deadline::after(now, CREATE_MS).map_err(store)?;
        let until = until.min(input.deadline);
        let text = self.limits.json_bytes;
        let draft = draft_input::parse(input.value, text, self.clock, until, meter)
            .map_err(DraftError::Input)?;
        let maximum = MAX_BYTES.min(self.limits.message_bytes as u64);
        let (message, digest) = self.compose(&draft, maximum, meter)?;
        let content = Content {
            bytes: &message.bytes,
            digest,
        };
        let random = || self.random().map_err(store);
        let (email, blob, new) = (random()?, random()?, random()?);
        let quotas = self.service.quotas;
        let done = self.apply(input.expected, Some(content), |db, last| {
            let folder = [Value::Bytes(draft.mailbox.as_bytes())];
            let args = [
                Arg::Value(Value::Bytes(self.account.as_bytes())),
                Arg::Array(&folder),
            ];
            let found = singleton(db, "mailbox_rows", &args, |row| {
                sequence_within(row, 6, last)
            })?;
            let thread = thread(db, self.account, last, &message.anchors)?;
            Ok(Create {
                content,
                message_id: &message.message_id,
                email,
                blob,
                thread: thread.map_or(new, |thread| *thread.as_bytes()),
                new_thread: thread.is_none(),
                mailbox: draft.mailbox,
                found: found.is_some(),
                attached: &draft.attachments,
                device: *self.device.as_bytes(),
                caps: [quotas.body_bytes, quotas.blob_count],
            })
        });
        let done = match done {
            // An attachment expired since it was read.
            Err(Error::NotFound) => return Err(ATTACHMENTS),
            done => done.map_err(store)?,
        };
        if !done.plan.found {
            return Err(FOLDER);
        }
        Ok(DraftCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            email: EmailId::from_bytes(email),
            blob: BlobId::from_bytes(blob),
            thread: ThreadId::from_bytes(done.plan.thread),
            size: content.bytes.len() as u64,
            outcome: done.outcome,
            admission_stopped: false,
            cleanup_error: None,
        })
    }
}

impl Changes<'_> {
    /// The message `draft` describes, and the digest of its bytes.
    fn compose(
        &self,
        draft: &Draft<'_>,
        maximum: u64,
        meter: &mut Meter,
    ) -> Result<(receiving_data::Content, [u8; 32]), DraftError> {
        let budget = self.service.budget;
        let attached = &draft.attachments;
        let bodies = self.attached(attached, maximum, meter)?;
        let mut parts = td_alloc::with_capacity_in(budget, attached.len())
            .map_err(|_| store(Error::Capacity))?;
        parts.extend(
            attached
                .iter()
                .zip(&bodies)
                .map(|(part, bytes)| Attachment {
                    name: part.name,
                    content_type: part.content_type,
                    description: part.description,
                    bytes,
                }),
        );
        draft_compose::compose(budget, &draft.message(), &parts, maximum, self.clock, meter)
            // One over `maximum` is refused as too large, not for the quota.
            .map_err(|error| DraftError::Store(error.into()))
    }

    /// The bytes of each attachment, no more than `maximum` in all.
    fn attached(
        &self,
        attached: &[draft_input::Attachment<'_>],
        maximum: u64,
        meter: &mut Meter,
    ) -> Result<Vec<Buffer<u8>>, DraftError> {
        if attached.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.clock.sample().map_err(store)?.utc_ms;
        let budget = self.service.budget;
        let reader = (self.account, self.device);
        self.read(|db, last| {
            let mut found = with_capacity::<Found>(budget, attached.len())?;
            for part in attached {
                match blobs::find(db, reader, last, part.blob, now)? {
                    Some(body) => found.push(body),
                    None => return Ok(Err(ATTACHMENTS)),
                }
            }
            let lengths = found.iter().map(|found| found.row.length);
            let total = lengths.fold(0, u64::saturating_add);
            if total > maximum {
                return Ok(Err(DraftError::Store(Error::Quota.into())));
            }
            let charge = Charge {
                io_bytes: total,
                records: found.len() as u64,
                ..Charge::default()
            };
            let now = match self.clock.sample() {
                Ok(now) => now.monotonic,
                Err(error) => return Ok(Err(store(error))),
            };
            if let Err(stop) = meter.charge(now, charge) {
                return Ok(Err(store(match stop {
                    Stop::Deadline => Error::Deadline,
                    _ => Error::Capacity,
                })));
            }
            let mut bodies = with_capacity(budget, found.len())?;
            for found in found {
                bodies.push(found.read(db, budget)?);
            }
            Ok(Ok(bodies))
        })
        .map_err(store)?
    }
}
