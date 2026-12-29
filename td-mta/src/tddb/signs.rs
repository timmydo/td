//! The signs of life that the services give in the store.
use super::{
    owner::Owner,
    publish::{refusal, until, SETTLE},
    service::{capacity, Store},
};
use crate::ports::Error;
use std::time::Instant;
use td_alloc::{push_in, string_in};
use td_crypto::SystemEntropy;
use td_db_client::wire::{Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    snapshot,
    write::{Failure as Refused, Role},
};

/// What a service last said of itself, and when by the store's clock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sign {
    pub service: String,
    pub state: String,
    pub at: i64,
    /// When its process started, and how many starts came soon after one
    /// another by then, up to five.
    pub started_at: i64,
    pub starts: u64,
}

impl Store<'_> {
    /// Say of the service with this role that it is in `state` now, and
    /// whether its process has `started` since it last said anything.
    pub fn sign(&self, role: Role, state: &str, started: bool, end: Instant) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.connect(role, end, &mut entropy)?;
        let statement = db.statement("service_seen").ok_or(Error::Corrupt)?;
        let args = &[
            Arg::Value(Value::Text(state)),
            Arg::Value(Value::Bool(started)),
        ];
        match db.publish(&[CallIn { statement, args }], until(end), |_, _| ()) {
            // A start is counted, so once is enough. Waiting for the answer
            // may have taken all of the time until `end`.
            Err(Refused::Unknown { pending, .. }) => self
                .settle(&pending, Instant::now() + SETTLE, &mut entropy)
                .map_err(|_| Error::Busy),
            made => made.map_err(refusal),
        }
    }
}

impl Owner<'_> {
    /// The last sign of each service that ever gave one.
    pub fn signs(&mut self) -> Result<Vec<Sign>, Error> {
        let budget = self.store.budget;
        self.read(|db| {
            let mut signs = Vec::new();
            snapshot::known(db, "services", &[], (5, 1), |row| {
                let (
                    Some(Value::Text(service)),
                    Some(Value::Text(state)),
                    Some(Value::Time(at)),
                    Some(Value::Time(started_at)),
                    Some(Value::Uint(starts)),
                ) = (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                let sign = Sign {
                    service: string_in(budget, service).map_err(capacity)?,
                    state: string_in(budget, state).map_err(capacity)?,
                    at,
                    started_at,
                    starts,
                };
                push_in(budget, &mut signs, sign).map_err(capacity)
            })?;
            Ok(signs)
        })
    }
}
