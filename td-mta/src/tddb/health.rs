//! What the operator sees of a store that works.
use super::{
    owner::Owner,
    service::{capacity, client_error, id, selection, uint},
};
use crate::{ids::AccountId, ports::Error};
use td_alloc::{push_in, string_in};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot::{self, rows, singleton, Extent};

/// What of the mail that people sent is still here.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Queue {
    /// How long the message that waits longest has.
    pub oldest_ms: Option<i64>,
    /// How many accounts send nothing: until another configuration is
    /// selected, since the smart host refused the password, or until it
    /// shows a right certificate.
    pub held: usize,
}

/// How long an event is kept, as `log_sweep` has it.
const LOGGED_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// One event of the application log.
pub struct Logged {
    pub at: i64,
    pub service: String,
    /// The event as JSON.
    pub event: String,
}

impl Owner<'_> {
    /// The store's time.
    pub fn now(&mut self) -> Result<i64, Error> {
        let now = self.db()?.now().map_err(client_error);
        self.kept(now)
    }

    /// Every account the store has.
    pub(super) fn accounts(&mut self) -> Result<Vec<AccountId>, Error> {
        let budget = self.store.budget;
        self.read(|db| {
            let args = [Arg::Value(Value::Bytes(&[0; 16]))];
            let mut accounts = Vec::new();
            rows(db, "recovery_accounts", &args, |row| {
                let account = AccountId::from_bytes(id(row, 0)?);
                push_in(budget, &mut accounts, account).map_err(capacity)
            })?;
            Ok(accounts)
        })
    }

    pub fn queue(&mut self) -> Result<Queue, Error> {
        let known = self.accounts()?;
        let now = self.now()?;
        self.read(|db| {
            let selected = selection(db)?.map_or(0, |known| known.generation);
            let mut queue = Queue::default();
            for account in &known {
                let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
                let mut held = false;
                rows(db, "route_health_keys", &args, |row| {
                    held |= row.get(4) != Some(Value::Null) && uint(row, 4)? >= selected;
                    Ok(())
                })?;
                queue.held += usize::from(held);
                let sent = singleton(db, "queue_oldest", &args, |row| match row.get(0) {
                    Some(Value::Time(at)) => Ok(now.saturating_sub(at).max(0)),
                    _ => Err(snapshot::Error::Integrity),
                })?;
                queue.oldest_ms = queue.oldest_ms.max(sent);
            }
            Ok(queue)
        })
    }

    /// The last `count` events of the application log, the newest first, and
    /// none that is too old, though it goes only with the next one written.
    pub fn logged(&mut self, count: usize) -> Result<Vec<Logged>, Error> {
        let oldest = self.now()?.saturating_sub(LOGGED_MS);
        self.logged_since(oldest, count)
    }

    pub(super) fn logged_since(&mut self, oldest: i64, count: usize) -> Result<Vec<Logged>, Error> {
        let budget = self.store.budget;
        self.read(|db| {
            let mut found: Vec<Logged> = Vec::new();
            let (mut before, mut old) = (u64::MAX, false);
            loop {
                let args = [Arg::Value(Value::Uint(before))];
                let extent = snapshot::page(db, "log_page", &args, |row| {
                    let (
                        Some(Value::Time(at)),
                        Some(Value::Text(service)),
                        Some(Value::Text(event)),
                    ) = (row.get(1), row.get(2), row.get(3))
                    else {
                        return Err(snapshot::Error::Integrity);
                    };
                    before = uint(row, 0)?;
                    old |= at < oldest;
                    if old || found.len() == count {
                        return Ok(());
                    }
                    let one = Logged {
                        at,
                        service: string_in(budget, service).map_err(capacity)?,
                        event: string_in(budget, event).map_err(capacity)?,
                    };
                    push_in(budget, &mut found, one).map_err(capacity)
                })?;
                if old || found.len() == count || extent == Extent::Whole {
                    return Ok(found);
                }
            }
        })
    }
}
