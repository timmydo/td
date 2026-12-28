//! Filling the search index: the text of each message that has none there.
use super::{
    publish::{refusal, until, upload, upload_second, Content},
    service::{capacity, id, sequence_within, uint, Service},
    view::{digest, read_body, successor, Body},
    RoleSocket,
};
use crate::{
    format::row::BlobRow,
    ids::BlobId,
    jmap_request::dispatch::SearchFields,
    ports::Error,
    storage::{body::MAX_BODY_BYTES, search},
    store_fs::PinnedBlob,
};
use std::time::Instant;
use td_alloc::Buffer;
use td_crypto::SystemEntropy;
use td_db_client::wire::{AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, first},
    write::{Failure as Refused, Role, Writer},
};

/// One pass over the messages of all accounts that the index lacks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pass {
    /// The account and the text looked at last.
    after: Option<([u8; 16], [u8; 16])>,
    pub added: u64,
    /// Texts deleted meanwhile.
    pub skipped: u64,
}

/// A text the index lacks.
struct Lacking {
    account: [u8; 16],
    blob: [u8; 16],
    row: BlobRow,
    body: [u8; 32],
}

impl Service<'_> {
    /// Add the next text to the index, or its beginning if it cannot be read
    /// to its end, so that no pass comes back to it. False says that `pass`
    /// is over. After a failure, which is never the text's own, `pass` goes
    /// on with the text behind.
    pub fn index_next(
        &self,
        pass: &mut Pass,
        job: Instant,
        entropy: &mut SystemEntropy,
    ) -> Result<bool, Error> {
        let mut db = self.connect(Role::Owner, job, entropy)?;
        let read = self.read(&mut db, |db| {
            let Some(next) = lacking(db, pass.after)? else {
                return Ok(None);
            };
            pass.after = Some((next.account, next.blob));
            let length = Some(next.row.length).filter(|length| *length <= MAX_BODY_BYTES);
            let length = length.ok_or(snapshot::Error::Capacity)?;
            let length = usize::try_from(length).map_err(capacity)?;
            let mut bytes = Buffer::filled(self.budget, length, 0u8).map_err(capacity)?;
            read_body(db, &next.body, &next.row.digest, &mut bytes)?;
            Ok(Some((next, bytes)))
        })?;
        // The store closes a connection that is silent for as long as reading
        // a message may take.
        drop(db);
        let Some((next, bytes)) = read else {
            return Ok(false);
        };
        let text = {
            let mut body = Body {
                bytes: &bytes,
                end: job,
            };
            let blob = BlobId::from_bytes(next.blob);
            let mut pin = PinnedBlob::from_verified(&mut body, blob, next.row)?;
            search::prepare_start(&mut pin, self.schema.reading, job)?
        };
        drop(bytes);
        let mut db = self.connect(Role::Owner, job, entropy)?;
        if self.index(&mut db, &next, &text, job)? {
            pass.added += 1;
        } else {
            pass.skipped += 1;
        }
        Ok(true)
    }

    /// Whether the message was still there to be added.
    fn index(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        text: &Lacking,
        prepared: &search::Prepared,
        job: Instant,
    ) -> Result<bool, Error> {
        let fields = Content::of(&prepared.fields)?;
        let fields = upload(db, (fields.bytes, &fields.digest), job, |_| Ok(()))?;
        let candidate = Content::of(prepared.candidate_text.as_bytes())?;
        let candidate = (candidate.bytes, &candidate.digest);
        let candidate = upload_second(db, candidate, job, |_| Ok(()))?;
        let args = [
            Value::Bytes(self.epoch.as_bytes()),
            Value::Bytes(&text.account),
            Value::Bytes(&text.blob),
            Value::Uint(u64::from(SearchFields::VERSION)),
            Value::Uint(text.row.length),
            Value::Bytes(&text.row.digest),
            Value::Blob(&fields),
            Value::Bytes(&prepared.digest),
            Value::Blob(&candidate),
            Value::Bool(prepared.incomplete),
        ]
        .map(Arg::Value);
        let statement = db.statement("search_put").ok_or(Error::Corrupt)?;
        let call = CallIn {
            statement,
            args: &args,
        };
        // A lost answer needs no asking: the text is the same if made again,
        // and the next pass finds out whether it is there.
        match db.publish(&[call], until(job), |_, _| ()) {
            Ok(()) => Ok(true),
            Err(Refused::Aborted {
                reason: AbortReason::Constraint(abort::STALE),
                ..
            }) => Ok(false),
            Err(error) => Err(refusal(error)),
        }
    }
}

/// The first text the index lacks behind `after`.
fn lacking(
    db: &mut Writer<'_, RoleSocket>,
    after: Option<([u8; 16], [u8; 16])>,
) -> Result<Option<Lacking>, snapshot::Error> {
    let (account, blob) = match after {
        None => ([0; 16], [0; 16]),
        Some((account, blob)) => match successor(blob) {
            Some(blob) => (account, blob),
            None => match successor(account) {
                Some(account) => (account, [0; 16]),
                None => return Ok(None),
            },
        },
    };
    let args = [
        Value::Bytes(&account),
        Value::Bytes(&blob),
        Value::Bytes(&[0xff; 16]),
        Value::Bytes(&[0xff; 16]),
        Value::Uint(u64::from(SearchFields::VERSION)),
    ]
    .map(Arg::Value);
    // Each text asks again, so nothing behind it is read here.
    first(db, "search_prepare_blobs", &args, |row| {
        let (Some(Value::Bytes(sum)), Some(Value::Time(created_at)), Some(Value::Blob(body))) =
            (row.get(5), row.get(6), row.get(8))
        else {
            return Err(snapshot::Error::Integrity);
        };
        let last = uint(row, 2)?;
        for column in [3, 7] {
            sequence_within(row, column, last)?;
        }
        Ok(Lacking {
            account: id(row, 0)?,
            blob: id(row, 1)?,
            row: BlobRow {
                length: uint(row, 4)?,
                digest: digest(sum)?,
                created_at,
            },
            body: *body,
        })
    })
}
