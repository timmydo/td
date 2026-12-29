//! What the operator sees of a store that works.
use super::{
    owner::{complete, Owner, Selected},
    service::{capacity, client_error, id, selection, uint, Quotas},
    settings::parse,
};
use crate::{ids::AccountId, machine::Machine, ports::Error};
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

/// The account that has used most of what it may hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Full {
    pub account: AccountId,
    pub percent: u64,
}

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

    /// The account that is fullest under the configuration `selected`, in a
    /// store that holds at `most` so many bytes. None if there is no account,
    /// or no configuration that can be read.
    pub fn fullest(
        &mut self,
        selected: &Selected,
        machine: &Machine,
        most: u64,
    ) -> Result<Option<Full>, Error> {
        let budget = self.store.budget;
        let whole = complete(budget, &selected.text).map_err(|_| Error::Capacity)?;
        let Ok(loaded) = parse(budget, &whole, machine) else {
            return Ok(None);
        };
        let quotas = Quotas::of(loaded.candidate().resources().admission());
        self.fullest_of(quotas, most)
    }

    pub(super) fn fullest_of(&mut self, quotas: Quotas, most: u64) -> Result<Option<Full>, Error> {
        let known = self.accounts()?;
        let most_bytes = quotas.body_bytes.min(most);
        self.read(|db| {
            let mut fullest = None;
            for account in known {
                let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
                let used = singleton(db, "account_usage", &args, |row| {
                    Ok([
                        (uint(row, 0)?, most_bytes),
                        (uint(row, 1)?, quotas.blob_count),
                    ])
                })?;
                let shares = used.ok_or(snapshot::Error::Integrity)?;
                let shares = shares.map(|(used, most)| {
                    let percent = u128::from(used) * 100 / u128::from(most.max(1));
                    u64::try_from(percent).unwrap_or(u64::MAX)
                });
                let percent = shares.into_iter().max().unwrap_or(0);
                if fullest.is_none_or(|before: Full| before.percent < percent) {
                    fullest = Some(Full { account, percent });
                }
            }
            Ok(fullest)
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
                    held |= row.get(3) != Some(Value::Null) && uint(row, 3)? >= selected;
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
