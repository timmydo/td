//! Opening a store that was restored from a backup.
//!
//! The store may be older than what the server did before it was lost. Its
//! devices may have been revoked since, and its queue holds messages that
//! may have been sent since. Nobody else may be connected to it yet.
use super::{
    owner::{Failure, Owner},
    service::{capacity, client_error, id, uint},
};
use crate::ports::Error;
use std::time::{Duration, Instant};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot;

/// How long the store may take for one change or list. All of them together
/// may take as long as they need: a store that is not opened to the end is
/// thrown away.
const TURN: Duration = Duration::from_secs(60);
/// How old a snapshot may get before the store ends it.
const SNAPSHOT_MS: u32 = 60_000;
/// The recipients one call gives up on.
const TOGETHER: usize = 256;

/// What a restored store lost when it was opened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Released {
    pub devices: usize,
    /// Recipients that may or may not have got their message. Its sender
    /// gets a report.
    pub undecided: usize,
}

impl Owner<'_> {
    /// Give what comes next [`TURN`], on a connection of its own.
    fn turn(&mut self) -> &mut Self {
        self.over(Instant::now() + TURN);
        self
    }

    /// Revoke every device, give up on every message that still waited to be
    /// sent, and give the store a new epoch. After a failure the store stays
    /// closed: restore the backup again.
    pub fn release(&mut self) -> Result<Released, Failure> {
        let mut released = Released::default();
        let accounts = self.turn().accounts()?;
        for &account in &accounts {
            for device in self.turn().devices(account)? {
                if device.revoked.is_none() && self.turn().revoke_device(account, device.id)? {
                    released.devices += 1;
                }
            }
        }
        let old = self.epoch;
        let old = Value::Bytes(old.as_bytes());
        self.turn()
            .change(&[("maintenance_enter", &[Arg::Value(old)])])?;
        for account in &accounts {
            let account = Value::Bytes(account.as_bytes());
            loop {
                let undecided = self.turn().undecided(account)?;
                if undecided.is_empty() {
                    break;
                }
                for Waiting { id, first, count } in &undecided {
                    let now = self.turn().now()?;
                    let args = [
                        old,
                        account,
                        Value::Bytes(id),
                        Value::Uint(*first),
                        Value::Time(now),
                    ];
                    self.change(&[("recovery_quarantine", &args.map(Arg::Value))])?;
                    released.undecided += count;
                }
            }
            self.turn()
                .change(&[("recovery_account", &[old, account].map(Arg::Value))])?;
        }
        let new = self.random()?;
        let args = [old, Value::Bytes(&new)].map(Arg::Value);
        self.turn().change(&[("recovery_release", &args)])?;
        self.epoch = crate::ids::StoreEpoch::from_bytes(new);
        Ok(released)
    }

    /// Messages of `account` that wait, or parts of them, in the order in
    /// which to give up on them. There may be more once that is done.
    fn undecided(&mut self, account: Value<'_>) -> Result<Vec<Waiting>, Error> {
        let budget = self.store.budget;
        let mut found = Vec::<Waiting>::new();
        // The store is closed, so the reads of a service are refused.
        let begun = self.db()?.begin(SNAPSHOT_MS).map_err(client_error);
        self.kept(begun)?;
        let args = [account, Value::Bytes(&[0; 16]), Value::Uint(0)].map(Arg::Value);
        let read = snapshot::page(self.db()?, "recovery_pending", &args, |row| {
            let id = id(row, 0)?;
            if row.get(2) != Some(Value::Null) || uint(row, 3)? != 0 {
                return Err(snapshot::Error::Integrity);
            }
            match found.last_mut() {
                Some(last) if last.id == id && last.count < TOGETHER => last.count += 1,
                _ => {
                    let first = uint(row, 1)?;
                    let next = Waiting {
                        id,
                        first,
                        count: 1,
                    };
                    td_alloc::push_in(budget, &mut found, next).map_err(capacity)?;
                }
            }
            Ok(())
        });
        let extent = self.kept(read.map_err(super::service::read_error))?;
        let ended = self.db()?.end().map_err(client_error);
        self.kept(ended)?;
        // The list may end before the last message does. It is longer than
        // the recipients of one, so what is before the last is whole.
        if extent == snapshot::Extent::Cut && found.len() > 1 {
            found.pop();
        }
        Ok(found)
    }
}

/// Recipients of one message, as many as one call gives up on.
struct Waiting {
    id: [u8; 16],
    /// The ordinal of the first of them.
    first: u64,
    count: usize,
}
