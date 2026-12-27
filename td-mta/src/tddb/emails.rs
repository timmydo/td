//! What a change of emails asks the store about them.
use super::{
    change::Id,
    service::{capacity, id, sequence_within},
    RoleSocket,
};
use crate::{ids::AccountId, storage::mailboxes::MAX_MAILBOXES};
use td_alloc::Budget;
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, known},
    write::Writer,
};

/// An email and a folder, or a folder and an email.
pub(super) type Pair = (Id, Id);

/// Ids to ask the store about.
pub(super) struct Ids<'a>(Vec<Value<'a>>);

impl<'a> Ids<'a> {
    /// The ids, at most `limit` of them.
    pub(super) fn new(
        budget: &Budget,
        limit: usize,
        ids: impl Iterator<Item = &'a Id>,
    ) -> Result<Self, snapshot::Error> {
        let mut values = with_capacity(budget, limit)?;
        values.extend(ids.take(limit).map(|id| Value::Bytes(id)));
        Ok(Self(values))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every row of a query that takes only the account and these ids. For
    /// one of them it has at most `each.0` rows of its first table, and for
    /// one of those `each.1` of the others.
    pub(super) fn query(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        name: &str,
        account: AccountId,
        each: (usize, usize),
        take: impl FnMut(Row<'_>) -> Result<(), snapshot::Error>,
    ) -> Result<(), snapshot::Error> {
        if self.is_empty() {
            return Ok(());
        }
        let args = [
            Arg::Value(Value::Bytes(account.as_bytes())),
            Arg::Array(&self.0),
        ];
        let most = (self.0.len().saturating_mul(each.0), each.1);
        known(db, name, &args, most, take)
    }
}

pub(super) fn with_capacity<T>(budget: &Budget, count: usize) -> Result<Vec<T>, snapshot::Error> {
    td_alloc::with_capacity_in(budget, count).map_err(capacity)
}

/// The most emails one query for their folders takes.
pub(super) const FILED: usize = 15;

/// Each of at most [`FILED`] emails with each folder it is in, in order.
pub(super) fn memberships(
    budget: &Budget,
    db: &mut Writer<'_, RoleSocket>,
    account: AccountId,
    last: u64,
    emails: &Ids<'_>,
    held: &mut Vec<Pair>,
) -> Result<(), snapshot::Error> {
    held.clear();
    // One more than an email may have.
    let each = (1, MAX_MAILBOXES + 1);
    emails.query(db, "email_memberships", account, each, |row| {
        sequence_within(row, 2, last)?;
        sequence_within(row, 3, last)?;
        td_alloc::push_in(budget, held, (id(row, 0)?, id(row, 1)?)).map_err(capacity)
    })?;
    held.sort_unstable();
    Ok(())
}

/// The rows of `email` among `held`.
pub(super) fn of<'a>(held: &'a [Pair], email: &Id) -> Result<&'a [Pair], snapshot::Error> {
    let start = held.partition_point(|(id, _)| id < email);
    let end = held.partition_point(|(id, _)| id <= email);
    held.get(start..end)
        .filter(|own| own.len() <= MAX_MAILBOXES)
        .ok_or(snapshot::Error::Integrity)
}
