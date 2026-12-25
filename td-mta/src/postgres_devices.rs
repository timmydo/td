//! Owner-side device preparation. Observations grant no serving authority.
use crate::postgres_probe::Client;
use crate::{
    device_credentials::{
        self, operation, DeviceError, Presented, DEVICE_CAPACITY, DEVICE_RECORDS,
    },
    ids::{AccountId, DeviceId, StoreEpoch},
    postgres_probe::{self, Request},
    postgres_schema,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

#[path = "postgres_device_list.rs"]
mod listing;
pub use listing::{list, DeviceSummary};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Schema(postgres_schema::Error),
    Connection(postgres_probe::Error),
    Epoch,
    Missing,
    Invalid,
    Conflict,
    Capacity,
    /// The Creation outlived `CREATION_LIFETIME` without a stored receipt.
    Stale,
    Crypto,
    Database,
    /// Retain the same prepared operation. The original COMMIT may settle later.
    Indeterminate,
}

/// A revoked device row is deleted once its revocation, stamped by the database
/// clock, is older than this; no record then holds its credential.
pub const REVOKED_RETENTION_MS: i64 = 30 * 24 * 3_600_000;
pub use operation::{Creation, Revocation, RevocationOutcome, CREATION_LIFETIME};

fn preparation(error: DeviceError) -> Error {
    match error {
        DeviceError::Invalid => Error::Invalid,
        DeviceError::Unavailable => Error::Crypto,
    }
}

pub fn prepare_creation(
    epoch: StoreEpoch,
    account: AccountId,
    label: &str,
    created_ms: u64,
) -> Result<Creation, Error> {
    operation::prepare_creation(epoch, account, label, created_ms).map_err(preparation)
}

pub fn prepare_revocation(
    epoch: StoreEpoch,
    account: AccountId,
    device: DeviceId,
    revoked_ms: u64,
) -> Result<Revocation, Error> {
    operation::prepare_revocation(epoch, account, device, revoked_ms).map_err(preparation)
}

struct CreationRow {
    id: DeviceId,
    salt: [u8; 32],
    verifier: [u8; 32],
    label: operation::Label,
    created: i64,
    digest: [u8; 32],
    stale: bool,
}
enum Action {
    Create(CreationRow),
    Revoke(Revocation),
}
enum Change {
    Known(RevocationOutcome),
    Write(RevocationOutcome),
}

pub fn publish_creation(
    request: &Request<'_>,
    deadline: Instant,
    creation: &Creation,
) -> Result<(), Error> {
    let row = CreationRow {
        id: creation.credential.id,
        salt: creation.credential.salt,
        verifier: creation.credential.verifier,
        label: creation.label,
        created: creation.created,
        digest: creation.digest,
        stale: creation.stale(),
    };
    mutate(
        request,
        deadline,
        creation.epoch,
        creation.account,
        Action::Create(row),
    )
    .map(|_| ())
}

pub fn publish_revocation(
    request: &Request<'_>,
    deadline: Instant,
    revocation: &Revocation,
) -> Result<RevocationOutcome, Error> {
    mutate(
        request,
        deadline,
        revocation.epoch,
        revocation.account,
        Action::Revoke(*revocation),
    )
}

fn mutate(
    request: &Request<'_>,
    deadline: Instant,
    epoch: StoreEpoch,
    account: AccountId,
    action: Action,
) -> Result<RevocationOutcome, Error> {
    let attempted = Arc::new(AtomicBool::new(false));
    let marker = attempted.clone();
    // Retirement and the record counts outgrow the ordinary 128-frame budget.
    let result = postgres_probe::with_mutation_client(request, deadline, move |client| {
        begin(client, epoch)?;
        // Every device writer takes the account fence before device rows.
        let rows = client
            .query(
                "SELECT id FROM td_mta.accounts WHERE id=$1 FOR UPDATE",
                &[&account.as_bytes().as_slice()],
            )
            .map_err(|_| Error::Database)?;
        if rows.len() != 1 {
            return Err(Error::Missing);
        }
        let change = match action {
            Action::Create(row) => create(client, account, row)?,
            Action::Revoke(revocation) => revoke(client, revocation)?,
        };
        match change {
            Change::Known(outcome) => Ok(outcome),
            Change::Write(outcome) => {
                marker.store(true, Ordering::Relaxed);
                client.commit().map_err(|_| Error::Indeterminate)?;
                Ok(outcome)
            }
        }
    });
    match result {
        Ok(result) => result,
        Err(_) if attempted.load(Ordering::Relaxed) => Err(Error::Indeterminate),
        Err(error) => Err(Error::Connection(error)),
    }
}

fn begin(client: &postgres_probe::Client, epoch: StoreEpoch) -> Result<(), Error> {
    let receipt = client.inspect_schema().map_err(Error::Schema)?;
    if receipt.store_epoch != epoch {
        return Err(Error::Epoch);
    }
    client
        .batch("BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL synchronous_commit=on; SET LOCAL idle_in_transaction_session_timeout=10000")
        .map_err(|_| Error::Database)
}

fn create(client: &Client, account: AccountId, row: CreationRow) -> Result<Change, Error> {
    let rows = client
        .query(
            "SELECT creation_digest FROM td_mta.devices WHERE account=$1 AND id=$2 LIMIT 2",
            &[
                &account.as_bytes().as_slice(),
                &row.id.as_bytes().as_slice(),
            ],
        )
        .map_err(|_| Error::Database)?;
    if let Some(existing) = rows.first() {
        let stored: &[u8] = existing.try_get(0).map_err(|_| Error::Invalid)?;
        if rows.len() != 1 || stored != row.digest {
            return Err(Error::Conflict);
        }
        return Ok(Change::Known(RevocationOutcome::Recorded));
    }
    if row.stale {
        return Err(Error::Stale);
    }
    // Rows are bounded by DEVICE_RECORDS, so this deletes at most that many.
    client
        .execute(
            "DELETE FROM td_mta.devices WHERE account=$1 AND revoked_at<(extract(epoch FROM clock_timestamp())*1000)::bigint-$2::bigint",
            &[&account.as_bytes().as_slice(), &REVOKED_RETENTION_MS],
        )
        .map_err(|_| Error::Database)?;
    let limit = i64::try_from(DEVICE_RECORDS.checked_add(1).ok_or(Error::Capacity)?)
        .map_err(|_| Error::Capacity)?;
    // Active rows are a subset of the bounded scan, exact whenever it is not full.
    let counts = client
        .query_one(
            "SELECT count(*) FILTER (WHERE revoked_at IS NULL),count(*) FROM (SELECT revoked_at FROM td_mta.devices WHERE account=$1 LIMIT $2) bounded",
            &[&account.as_bytes().as_slice(), &limit],
        )
        .map_err(|_| Error::Database)?;
    for (column, cap) in [(0, DEVICE_CAPACITY), (1, DEVICE_RECORDS)] {
        let count: i64 = counts.try_get(column).map_err(|_| Error::Invalid)?;
        if usize::try_from(count).map_err(|_| Error::Invalid)? >= cap {
            return Err(Error::Capacity);
        }
    }
    let written = client.execute("INSERT INTO td_mta.devices (account,id,salt,verifier,label,created_at,creation_digest) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&account.as_bytes().as_slice(), &row.id.as_bytes().as_slice(), &row.salt.as_slice(),
        &row.verifier.as_slice(), &row.label.as_str(), &row.created, &row.digest.as_slice()]).map_err(|_| Error::Database)?;
    if written != 1 {
        return Err(Error::Invalid);
    }
    Ok(Change::Write(RevocationOutcome::Recorded))
}

fn revoke(client: &Client, operation: Revocation) -> Result<Change, Error> {
    let rows = client.query("SELECT id,revocation_digest FROM td_mta.devices WHERE account=$1 AND revocation_id=$2 LIMIT 2",
        &[&operation.account.as_bytes().as_slice(), &operation.id.as_bytes().as_slice()]).map_err(|_| Error::Database)?;
    if let Some(row) = rows.first() {
        let id: &[u8] = row.try_get(0).map_err(|_| Error::Invalid)?;
        let digest: &[u8] = row.try_get(1).map_err(|_| Error::Invalid)?;
        if rows.len() != 1 || id != operation.device.as_bytes() || digest != operation.digest {
            return Err(Error::Conflict);
        }
        return Ok(Change::Known(RevocationOutcome::Recorded));
    }
    let rows = client
        .query(
            "SELECT revoked_at FROM td_mta.devices WHERE account=$1 AND id=$2 LIMIT 2",
            &[
                &operation.account.as_bytes().as_slice(),
                &operation.device.as_bytes().as_slice(),
            ],
        )
        .map_err(|_| Error::Database)?;
    let row = rows.first().ok_or(Error::Missing)?;
    if rows.len() != 1 {
        return Err(Error::Invalid);
    }
    let revoked: Option<i64> = row.try_get(0).map_err(|_| Error::Invalid)?;
    if revoked.is_some() {
        return Ok(Change::Known(RevocationOutcome::AlreadyRevoked));
    }
    // The database clock, not the requester's, dates the revocation: retention
    // counts from it.
    let written = client.execute("UPDATE td_mta.devices SET revoked_at=(extract(epoch FROM clock_timestamp())*1000)::bigint,revocation_id=$3,revocation_digest=$4 WHERE account=$1 AND id=$2 AND revoked_at IS NULL",
        &[&operation.account.as_bytes().as_slice(), &operation.device.as_bytes().as_slice(),
        &operation.id.as_bytes().as_slice(), &operation.digest.as_slice()]).map_err(|_| Error::Database)?;
    if written != 1 {
        return Err(Error::Invalid);
    }
    Ok(Change::Write(RevocationOutcome::Recorded))
}

/// Cold credential observation on a fresh primary snapshot. This closes the
/// snapshot before return and grants no authority for a later mail operation.
pub fn check(
    request: &Request<'_>,
    deadline: Instant,
    epoch: StoreEpoch,
    account: AccountId,
    password: &[u8],
) -> Result<Option<DeviceId>, Error> {
    let Some(presented) = Presented::parse(password) else {
        return Ok(None);
    };
    let result = postgres_probe::with_client(request, deadline, move |client| {
            let receipt = client.inspect_schema().map_err(Error::Schema)?;
            if receipt.store_epoch != epoch { return Err(Error::Epoch); }
            client.batch("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL idle_in_transaction_session_timeout=10000").map_err(|_| Error::Database)?;
            authenticate(client, account, presented)
        }).map_err(Error::Connection)?;
    if Instant::now() >= deadline {
        return Err(Error::Connection(postgres_probe::Error::Deadline));
    }
    result
}

// Caller owns an admitted primary transaction; never reuse the result outside it.
pub(crate) fn authenticate(
    client: &Client,
    account: AccountId,
    presented: Presented,
) -> Result<Option<DeviceId>, Error> {
    let device = presented.id();
    let (salt, expected, active) = credential_row(client, account, device)?;
    let matched = presented
        .matches(account, &salt, &expected)
        .map_err(|_| Error::Crypto)?;
    Ok((active && matched).then_some(presented.id()))
}

/// Compare an admitted stream with the current row without keeping a password
/// or a database verifier in its connection slot.
pub(crate) fn event_stamp(
    client: &Client,
    principal: crate::http_auth::Principal,
    credential: crate::http_auth::EventCredential<Presented>,
) -> Result<Option<[u8; 32]>, Error> {
    let row = credential_row(client, principal.account, principal.device)?;
    operation::event_stamp(principal, credential, row).map_err(preparation)
}
fn credential_row(
    client: &Client,
    account: AccountId,
    device: DeviceId,
) -> Result<([u8; 32], [u8; 32], bool), Error> {
    let rows = client.query("SELECT salt,verifier,revoked_at FROM td_mta.devices WHERE account=$1 AND id=$2 LIMIT 2",
                &[&account.as_bytes().as_slice(), &device.as_bytes().as_slice()]).map_err(|_| Error::Database)?;
    if rows.len() > 1 {
        return Err(Error::Invalid);
    }
    Ok(if let Some(row) = rows.first() {
        let salt: &[u8] = row.try_get(0).map_err(|_| Error::Invalid)?;
        let expected: &[u8] = row.try_get(1).map_err(|_| Error::Invalid)?;
        let revoked: Option<i64> = row.try_get(2).map_err(|_| Error::Invalid)?;
        (
            salt.try_into().map_err(|_| Error::Invalid)?,
            expected.try_into().map_err(|_| Error::Invalid)?,
            revoked.is_none(),
        )
    } else {
        ([0; 32], [0; 32], false)
    })
}
