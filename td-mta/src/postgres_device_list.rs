//! Bounded historical device metadata for explicit administration.
use super::{
    device_credentials, postgres_probe, AccountId, DeviceId, Error, Request, StoreEpoch,
    DEVICE_RECORDS,
};
use std::time::Instant;

/// Public registry metadata only; no credential verifier or serving authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceSummary {
    pub id: DeviceId,
    pub label: String,
    pub created_at: u64,
    pub revoked_at: Option<u64>,
}

/// Inspect one account's complete bounded registry, including revoked devices.
/// The caller supplies database administration credentials and an expected epoch.
pub fn list(
    request: &Request<'_>,
    deadline: Instant,
    epoch: StoreEpoch,
    account: AccountId,
) -> Result<Vec<DeviceSummary>, Error> {
    let result = postgres_probe::with_mailbox_client(request, deadline, move |client| {
            let schema = client.inspect_schema().map_err(Error::Schema)?;
            if schema.store_epoch != epoch {
                return Err(Error::Epoch);
            }
            client.batch("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL idle_in_transaction_session_timeout=10000").map_err(|_| Error::Database)?;
            if client.query("SELECT id FROM td_mta.accounts WHERE id=$1", &[&account.as_bytes().as_slice()]).map_err(|_| Error::Database)?.is_empty() {
                return Err(Error::Missing);
            }
            let limit = i64::try_from(DEVICE_RECORDS.checked_add(1).ok_or(Error::Capacity)?)
                .map_err(|_| Error::Capacity)?;
            let rows = client.query("SELECT id,label,created_at,revoked_at FROM td_mta.devices WHERE account=$1 ORDER BY id LIMIT $2",
                &[&account.as_bytes().as_slice(), &limit]).map_err(|_| Error::Database)?;
            if rows.len() > DEVICE_RECORDS {
                return Err(Error::Capacity);
            }
            let mut devices = td_alloc::with_capacity_in(client, rows.len()).map_err(|_| Error::Capacity)?;
            for row in &rows {
                let id: &[u8] = row.try_get(0).map_err(|_| Error::Invalid)?;
                let id = DeviceId::from_bytes(id.try_into().map_err(|_| Error::Invalid)?);
                let label: &str = row.try_get(1).map_err(|_| Error::Invalid)?;
                device_credentials::valid_label(label).map_err(|_| Error::Invalid)?;
                let created: i64 = row.try_get(2).map_err(|_| Error::Invalid)?;
                let revoked: Option<i64> = row.try_get(3).map_err(|_| Error::Invalid)?;
                let created_at = u64::try_from(created).map_err(|_| Error::Invalid)?;
                let revoked_at = revoked.map(u64::try_from).transpose().map_err(|_| Error::Invalid)?;
                let device = DeviceSummary {
                    id,
                    label: td_alloc::string_in(client, label).map_err(|_| Error::Capacity)?,
                    created_at,
                    revoked_at,
                };
                td_alloc::push_in(client, &mut devices, device).map_err(|_| Error::Capacity)?;
            }
            client.rollback().map_err(|_| Error::Database)?;
            Ok(devices)
        }).map_err(Error::Connection)?;
    if Instant::now() >= deadline {
        return Err(Error::Connection(postgres_probe::Error::Deadline));
    }
    result
}
