//! The signs of life that the services give in the store.
use super::{
    owner::Owner,
    publish::{refusal, until},
    service::{capacity, Store},
};
use crate::ports::Error;
use std::time::Instant;
use td_alloc::{push_in, string_in};
use td_crypto::SystemEntropy;
use td_db_client::wire::{Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{snapshot, write::Role};

/// What a service last said of itself, and when by the store's clock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sign {
    pub service: String,
    pub state: String,
    pub at: i64,
}

impl Store<'_> {
    /// Say of the service called `name` that it is in `state` now.
    pub fn sign(&self, role: Role, name: &str, state: &str, end: Instant) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.connect(role, end, &mut entropy)?;
        let statement = db.statement("service_seen").ok_or(Error::Corrupt)?;
        let args = &[name, state].map(|text| Arg::Value(Value::Text(text)));
        db.publish(&[CallIn { statement, args }], until(end), |_, _| ())
            .map_err(refusal)
    }
}

impl Owner<'_> {
    /// The last sign of each service that ever gave one.
    pub fn signs(&mut self) -> Result<Vec<Sign>, Error> {
        let budget = self.store.budget;
        self.read(|db| {
            let mut signs = Vec::new();
            snapshot::known(db, "services", &[], (5, 1), |row| {
                let (Some(Value::Text(service)), Some(Value::Text(state)), Some(Value::Time(at))) =
                    (row.get(0), row.get(1), row.get(2))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                let sign = Sign {
                    service: string_in(budget, service).map_err(capacity)?,
                    state: string_in(budget, state).map_err(capacity)?,
                    at,
                };
                push_in(budget, &mut signs, sign).map_err(capacity)
            })?;
            Ok(signs)
        })
    }
}
