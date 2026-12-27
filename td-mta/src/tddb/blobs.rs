//! The bytes an account keeps: those its devices upload, to use in a message
//! before they expire, and those they download.
use super::{
    change::{Calls, Changes, Plan},
    emails::with_capacity,
    publish::Content,
    service::{capacity, id, sequence, sequence_within, uint, Service},
    view::{admitted, digest, read_body, time, Body},
    Api, RoleSocket,
};
use crate::{
    admission::work::{Charge, Meter},
    device_credentials::Presented,
    format::row::BlobRow,
    https_api::Completion,
    https_download::{send_verified, Failure, Request as Download},
    https_exchange::Sender,
    https_upload::{Request, Response},
    https_upload_body::Plan as Ingress,
    ids::{AccountId, BlobId, DeviceId},
    limits::MAX_MESSAGE_BYTES,
    ports::{Clock, CommitFailure, Deadline, Error, Tick, Transport},
    smtp_receiving::Control,
    store_fs::PinnedBlob,
};
use std::time::Instant;
use td_alloc::{Budget, Buffer};
use td_crypto::SystemEntropy;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, singleton},
    write::{Role, Writer},
};

/// The most bytes one stored body has.
pub(super) const MAX_BYTES: u64 = MAX_MESSAGE_BYTES as u64;
/// How long the store may take to keep an upload or to give a download.
const STORE_MS: u64 = 60_000;
const READ_MS: u64 = 30_000;
/// The most expired uploads one new upload removes, and one call for them.
const EXPIRED: usize = 64;
const EXPIRED_CALL: usize = 16;

/// A stored body an account's device may read.
pub(super) struct Found {
    pub(super) row: BlobRow,
    body: [u8; 32],
}

/// The body `blob` of `account`, if one of its emails or submissions has it
/// or `device` uploaded it and its time is not over.
pub(super) fn find(
    db: &mut Writer<'_, RoleSocket>,
    (account, device): (AccountId, DeviceId),
    last: u64,
    blob: BlobId,
) -> Result<Option<Found>, snapshot::Error> {
    let args = [
        Value::Bytes(account.as_bytes()),
        Value::Bytes(blob.as_bytes()),
    ]
    .map(Arg::Value);
    let found = singleton(db, "blob_read", &args, |row| {
        sequence_within(row, 3, last)?;
        let (Some(Value::Bytes(sum)), Some(Value::Blob(body))) = (row.get(1), row.get(4)) else {
            return Err(snapshot::Error::Integrity);
        };
        let found = Found {
            row: BlobRow {
                length: uint(row, 0)?,
                digest: digest(sum)?,
                created_at: time(row, 2)?,
            },
            body: *body,
        };
        let used = [row.get(5), row.get(6)].contains(&Some(Value::Bool(true)));
        Ok((found, used))
    })?;
    let Some((found, used)) = found else {
        return Ok(None);
    };
    if used {
        return Ok(Some(found));
    }
    // The store's clock decides, which the upload got its time from.
    let now = db.now().map_err(snapshot::Error::Client)?;
    let own = singleton(db, "blob_lease", &args, |row| {
        Ok(id(row, 0)? == *device.as_bytes() && time(row, 1)? > now)
    })?
    .unwrap_or(false);
    Ok(own.then_some(found))
}

impl Found {
    /// The whole body, verified.
    pub(super) fn read(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        budget: &Budget,
    ) -> Result<Buffer<u8>, snapshot::Error> {
        let length = usize::try_from(self.row.length).map_err(capacity)?;
        let mut bytes = Buffer::filled(budget, length, 0u8).map_err(capacity)?;
        read_body(db, &self.body, &self.row.digest, &mut bytes)?;
        Ok(bytes)
    }
}

/// The next uploads to remove, whose time is over.
struct Expired(Vec<[u8; 16]>);

impl Expired {
    fn find(
        db: &mut Writer<'_, RoleSocket>,
        budget: &Budget,
        account: AccountId,
    ) -> Result<Self, snapshot::Error> {
        let mut found = with_capacity(budget, EXPIRED)?;
        // The store's clock decides, not this machine's.
        let now = db.now().map_err(snapshot::Error::Client)?;
        let args = [Value::Bytes(account.as_bytes()), Value::Time(now)].map(Arg::Value);
        let mut bytes = 0u64;
        let _ = snapshot::page(db, "expired_leases", &args, |row| {
            // One transaction removes no more than two of the largest.
            bytes = bytes.saturating_add(uint(row, 2)?);
            if bytes <= 2 * MAX_BYTES && found.len() < EXPIRED {
                found.push(id(row, 0)?);
            }
            Ok(())
        })?;
        Ok(Self(found))
    }
}

impl Plan for Expired {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        for some in self.0.chunks(EXPIRED_CALL) {
            for blob in some {
                calls.id(blob)?;
            }
            calls.add_unnumbered("lease_reclaim", &[])?;
        }
        Ok(())
    }
}

struct Upload<'a> {
    content: Content<'a>,
    blob: [u8; 16],
    device: DeviceId,
    /// How long it stays unless a message uses it.
    keep_ms: i64,
    expired: Expired,
    caps: [u64; 3],
}

impl Plan for Upload<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        self.expired.calls(calls)?;
        let [body, count, uploads] = self.caps.map(Value::Uint);
        calls.add(
            "upload_publish",
            &[
                Value::Bytes(self.device.as_bytes()),
                Value::Bytes(&self.blob),
                calls.content()?,
                Value::Uint(self.content.bytes.len() as u64),
                Value::Bytes(&self.content.digest),
                Value::Time(self.keep_ms),
                body,
                count,
                uploads,
            ],
        )
    }
}

impl Changes<'_> {
    /// Keep `bytes` for this device to use, for as long as `keep_ms`. The
    /// store may or may not have them if this returns no id.
    pub(super) fn upload(&self, bytes: &[u8], keep_ms: i64) -> Result<Option<BlobId>, Error> {
        match self.keep(bytes, keep_ms) {
            // What is refused removes nothing, so more may be over than one
            // upload clears away.
            Err(Error::Quota) if self.clear()? => self.keep(bytes, keep_ms),
            done => done,
        }
    }

    /// Remove every upload whose time is over. False says there was none.
    fn clear(&self) -> Result<bool, Error> {
        let mut some = false;
        loop {
            let find = |db: &mut Writer<'_, RoleSocket>, _| {
                Expired::find(db, self.service.budget, self.account)
            };
            let done = self.apply(None, None, find)?;
            if done.plan.0.is_empty() {
                return Ok(some);
            }
            match done.outcome {
                Err(CommitFailure::Rejected(error)) => return Err(error),
                // The next look says whether an unknown one was made.
                _ => some = true,
            }
        }
    }

    fn keep(&self, bytes: &[u8], keep_ms: i64) -> Result<Option<BlobId>, Error> {
        let content = Content::of(bytes)?;
        let blob = self.random()?;
        let quotas = self.service.quotas;
        let done = self.apply(None, Some(content), |db, _| {
            // The next upload removes what this one leaves.
            let expired = Expired::find(db, self.service.budget, self.account)?;
            Ok(Upload {
                content,
                blob,
                device: self.device,
                keep_ms,
                expired,
                caps: [quotas.body_bytes, quotas.blob_count, quotas.upload_bytes],
            })
        })?;
        match done.outcome {
            Ok(_) => Ok(Some(BlobId::from_bytes(blob))),
            Err(CommitFailure::Indeterminate(_)) => Ok(None),
            Err(CommitFailure::Rejected(error)) => Err(error),
        }
    }
}

impl Service<'_> {
    /// The verified body `blob` for a device that may read it.
    fn download(
        &self,
        account: AccountId,
        device: &Presented,
        blob: BlobId,
        end: Instant,
    ) -> Result<(BlobRow, Buffer<u8>), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.connect(Role::Frontend, end, &mut entropy)?;
        self.read(&mut db, |db| {
            let last = sequence(db, account)?;
            if !admitted(db, account, device)? {
                return Ok(Err(Error::Forbidden));
            }
            let Some(found) = find(db, (account, device.id()), last, blob)? else {
                return Ok(Err(Error::NotFound));
            };
            if found.row.length > MAX_BYTES {
                return Ok(Err(Error::Capacity));
            }
            Ok(Ok((found.row, found.read(db, self.budget)?)))
        })?
    }
}

impl Api<'_, '_, '_> {
    /// Take an upload. The answer to one that may or may not be stored is
    /// left out, so that the client sends it again; the other copy expires.
    pub(super) fn upload(
        &self,
        request: &Request<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Response, Error> {
        if request.account != self.account {
            return Err(Error::Forbidden);
        }
        let device = self.device(request.device, request.credentials)?;
        let limits = self.resources.limits();
        let maximum = MAX_BYTES.min(limits.message_bytes as u64);
        let (plan, mut meter) =
            Ingress::start(request, self.clock, control, self.admission.work(), maximum)?;
        let mut sender = Sender::new(
            transport,
            control,
            self.clock,
            self.timeouts,
            plan.body_deadline,
        )?;
        let bytes = plan.read(request, &mut sender, &mut meter, self.service.budget)?;
        let now = self.clock.sample()?.monotonic;
        let until = Deadline::after(now, STORE_MS)?.min(request.deadline);
        let changes = self.service.changes(
            self.account,
            &device,
            self.clock,
            limits,
            self.clock.deadline_instant(until)?,
            SystemEntropy::try_new()?,
        )?;
        let keep = i64::try_from(limits.upload_expiry_seconds).map_err(|_| Error::Invalid)?;
        let keep = keep.checked_mul(1000).ok_or(Error::Invalid)?;
        let length = bytes.len() as u64;
        match changes.upload(&bytes, keep)? {
            Some(blob) => {
                Response::created(self.account, blob, length, request.content_type, false)
            }
            None => Ok(Response::uncertain()),
        }
    }

    /// Send a stored body. The store is asked before the client gets a byte.
    pub(super) fn send(
        &self,
        request: &Download<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Completion, Failure> {
        let deadline = request.deadline;
        let mut sender = Sender::new(transport, control, self.clock, self.timeouts, deadline)
            .map_err(Failure::Before)?;
        sender.completion.keep_alive = request.keep_alive;
        self.send_body(request, &mut sender).map_err(|error| {
            if sender.started {
                Failure::Started(error)
            } else {
                Failure::Before(error)
            }
        })?;
        Ok(sender.completion)
    }

    fn send_body(&self, request: &Download<'_>, sender: &mut Sender<'_>) -> Result<(), Error> {
        let target = request.target;
        if target.account() != self.account {
            return Err(Error::NotFound);
        }
        let device = self.device(request.device, request.credentials)?;
        let started: Tick = sender.last;
        // The store has less time than the client, who may be slow.
        let until = Deadline::after(started, READ_MS)?.min(request.deadline);
        let end = self.clock.deadline_instant(until)?;
        let blob = target.blob();
        let (row, bytes) = self.service.download(self.account, &device, blob, end)?;
        let until = request.deadline;
        let end = self.clock.deadline_instant(until)?;
        let mut source = Body { bytes: &bytes, end };
        let mut pin = PinnedBlob::from_verified(&mut source, target.blob(), row)?;
        let work = self.admission.work();
        let mut meter = Meter::new(
            until,
            Charge {
                io_bytes: work.foreground_io_bytes,
                records: work.foreground_records,
                output_bytes: work.foreground_io_bytes,
                ..Charge::default()
            },
        );
        let limits = self.resources.limits();
        send_verified(&mut pin, &mut meter, target, limits, started, until, sender)
    }
}
