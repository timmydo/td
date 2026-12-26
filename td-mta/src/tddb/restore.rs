//! Opening a store that was restored from a backup.
//!
//! The store may be older than what the server did before it was lost. Its
//! devices may have been revoked since, and its queue holds messages that
//! may have been sent since. Nobody else may be connected to it yet.
use super::{
    owner::{Failure, Owner},
    service::{client_error, id, uint},
};
use crate::ports::Error;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot;

/// How old a snapshot may get before the store ends it.
const SNAPSHOT_MS: u32 = 60_000;

/// What a restored store lost when it was opened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Released {
    pub devices: usize,
    /// Recipients that may or may not have got their message. Its sender
    /// gets a report.
    pub undecided: usize,
}

impl Owner<'_> {
    /// Revoke every device, give up on every message that still waited to be
    /// sent, and give the store a new epoch. After a failure the store stays
    /// closed: restore the backup again.
    pub fn release(&mut self) -> Result<Released, Failure> {
        let mut released = Released::default();
        let accounts = self.accounts()?;
        for &account in &accounts {
            for device in self.devices(account)? {
                if device.revoked.is_none() && self.revoke_device(account, device.id)? {
                    released.devices += 1;
                }
            }
        }
        let old = self.epoch;
        let old = Value::Bytes(old.as_bytes());
        self.change(&[("maintenance_enter", &[Arg::Value(old)])])?;
        for account in &accounts {
            let account = Value::Bytes(account.as_bytes());
            while let Some((submission, first, count)) = self.undecided(account)? {
                let now = self.db()?.now().map_err(client_error)?;
                let args = [
                    old,
                    account,
                    Value::Bytes(&submission),
                    Value::Uint(first),
                    Value::Time(now),
                ];
                self.change(&[("recovery_quarantine", &args.map(Arg::Value))])?;
                released.undecided += count;
            }
            self.change(&[("recovery_account", &[old, account].map(Arg::Value))])?;
        }
        let new = self.random()?;
        let args = [old, Value::Bytes(&new)].map(Arg::Value);
        self.change(&[("recovery_release", &args)])?;
        self.epoch = crate::ids::StoreEpoch::from_bytes(new);
        Ok(released)
    }

    /// The first message of `account` that waits, with its first recipient
    /// that does and how many of them one call gives up on.
    fn undecided(&mut self, account: Value<'_>) -> Result<Option<([u8; 16], u64, usize)>, Error> {
        let mut found: Option<([u8; 16], u64, usize)> = None;
        // The store is closed, so the reads of a service are refused.
        self.db()?.begin(SNAPSHOT_MS).map_err(client_error)?;
        let args = [account, Value::Bytes(&[0; 16]), Value::Uint(0)].map(Arg::Value);
        // The others are found when these wait no longer.
        let read = snapshot::page(self.db()?, "recovery_pending", &args, |row| {
            let submission = id(row, 0)?;
            if row.get(2) != Some(Value::Null) || uint(row, 3)? != 0 {
                return Err(snapshot::Error::Integrity);
            }
            match &mut found {
                None => found = Some((submission, uint(row, 1)?, 1)),
                Some((first, _, count)) if *first == submission && *count < 256 => *count += 1,
                Some(_) => {}
            }
            Ok(())
        });
        let _ = read.map_err(super::service::read_error)?;
        self.db()?.end().map_err(client_error)?;
        Ok(found)
    }
}
