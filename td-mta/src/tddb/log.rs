//! The application log in the store: the last 65,536 events of the last
//! thirty days, up to 600 a minute from all services together.
use super::{
    publish::{refusal, until},
    service::{at_epoch, uint, Store},
};
use crate::{
    bounded::TextBuffer,
    ids::StoreEpoch,
    observability::{Event, MAX_EVENT_BYTES},
    ports::Error,
};
use std::time::Instant;
use td_alloc::push_in;
use td_crypto::SystemEntropy;
use td_db_client::wire::{results, AbortReason, Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::singleton,
    write::{Failure as Refused, Role},
};

/// The rows of the log, which are used in turn.
const SLOTS: u64 = 65_536;

impl Store<'_> {
    /// Add `events` of the service with this role, which the store names, or
    /// remove what is too old if there are none. False says that the minute is
    /// full and the last of them were only counted. A change whose answer was
    /// lost is not made again: no mail depends on the log.
    pub(super) fn log(
        &self,
        role: Role,
        epoch: StoreEpoch,
        events: &[Event],
        end: Instant,
    ) -> Result<bool, Error> {
        let mut texts = Vec::new();
        for event in events {
            let mut cell = [0; MAX_EVENT_BYTES];
            let mut text = TextBuffer::new(&mut cell);
            event.encode(&mut text).map_err(|_| Error::Invalid)?;
            let text = text.as_str().map_err(|_| Error::Invalid)?;
            let text = td_alloc::string_in(self.budget, text).map_err(|_| Error::Capacity)?;
            push_in(self.budget, &mut texts, text).map_err(|_| Error::Capacity)?;
        }
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = self.connect(role, end, &mut entropy)?;
        let [sweep, record] =
            ["log_sweep", "log_record"].map(|name| db.statement(name).ok_or(Error::Corrupt));
        let (sweep, record) = (sweep?, record?);
        while Instant::now() < end {
            let next = at_epoch(&mut db, epoch, |db| {
                singleton(db, "log_state", &[], |row| uint(row, 0))
            })?;
            let next = next.ok_or(Error::Corrupt)?;
            let mut rows = Vec::new();
            for (id, text) in (next..).zip(&texts) {
                let row = [
                    Value::Uint(id),
                    Value::Uint(id % SLOTS),
                    Value::Text(text),
                    Value::Bytes(epoch.as_bytes()),
                ];
                push_in(self.budget, &mut rows, row.map(Arg::Value))
                    .map_err(|_| Error::Capacity)?;
            }
            let mut calls = Vec::new();
            let mut statements = Vec::new();
            let first = CallIn {
                statement: sweep,
                args: &[],
            };
            let more = rows.iter().map(|args| CallIn {
                statement: record,
                args,
            });
            for call in std::iter::once(first).chain(more) {
                push_in(self.budget, &mut statements, call.statement)
                    .map_err(|_| Error::Capacity)?;
                push_in(self.budget, &mut calls, call).map_err(|_| Error::Capacity)?;
            }
            let schema = self.schema.schema();
            let done = db.publish(&calls, until(end), |_, bytes| {
                let mut stored = true;
                results(schema, &statements, bytes, &mut |_, row| {
                    stored &= matches!(row.get(0), Some(Value::Bool(true)));
                })
                .map(|()| stored)
            });
            match done {
                Ok(stored) => return stored.map_err(|_| Error::Corrupt),
                // Another service was faster.
                Err(Refused::Aborted {
                    reason: AbortReason::Constraint(abort::STALE),
                    ..
                }) => {}
                Err(refused) => return Err(refusal(refused)),
            }
        }
        Err(Error::Deadline)
    }
}
