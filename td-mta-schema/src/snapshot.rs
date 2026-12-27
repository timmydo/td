//! Reading as a service. Everything one request reads comes from one
//! snapshot, which first shows that the store is the expected one and is
//! in service. What it showed does not authorize a later write: every
//! write checks for itself.

use crate::write::Writer;
use td_db_client::client::{Continuation, Error as ClientError};
use td_db_client::wire::{Arg, Row};
use td_db_client::Transport;
use td_db_types::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The store holds no mail service yet.
    Uninitialized,
    /// The store has another epoch than the expected one.
    Epoch,
    /// The store is held for maintenance or not yet released after a
    /// restore.
    Blocked,
    /// The store contradicts itself or its schema.
    Integrity,
    /// The caller's memory budget is spent, or a query has more rows than
    /// its limit lets through.
    Capacity,
    /// The connection cannot be used again.
    Client(ClientError),
}

/// Run `read` in one snapshot of the store with `epoch`. `read` returns a
/// client's error at once, since the connection is of no use after it.
pub fn service<T: Transport, V>(
    db: &mut Writer<'_, T>,
    max_age_ms: u32,
    epoch: &[u8; 16],
    read: impl FnOnce(&mut Writer<'_, T>) -> Result<V, Error>,
) -> Result<V, Error> {
    db.begin(max_age_ms).map_err(Error::Client)?;
    let result = admitted(db, epoch).and_then(|()| read(db));
    // Another request would replace the refusal and its text.
    if matches!(result, Err(Error::Client(_))) {
        return result;
    }
    db.end().map_err(Error::Client)?;
    result
}

/// End the snapshot `service` runs in and go on in a new one, which has to
/// show the same service again.
pub fn renew<T: Transport>(
    db: &mut Writer<'_, T>,
    max_age_ms: u32,
    epoch: &[u8; 16],
) -> Result<(), Error> {
    db.end().map_err(Error::Client)?;
    db.begin(max_age_ms).map_err(Error::Client)?;
    admitted(db, epoch)
}

fn admitted<T: Transport>(db: &mut Writer<'_, T>, expected: &[u8; 16]) -> Result<(), Error> {
    let row = singleton(db, "runtime_admission", &[], |row| {
        match (row.get(0), row.get(1)) {
            (Some(Value::Bytes(epoch)), Some(Value::Bool(blocked))) => {
                Ok((epoch == expected.as_slice(), blocked))
            }
            _ => Err(Error::Integrity),
        }
    })?;
    match row {
        None => Err(Error::Uninitialized),
        Some((false, _)) => Err(Error::Epoch),
        Some((true, true)) => Err(Error::Blocked),
        Some((true, false)) => Ok(()),
    }
}

/// Whether a query gave all its rows.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extent {
    Whole,
    /// There were as many as its limit, so there may be more.
    Cut,
}

/// The rows of a query up to its limit, and whether that may have cut them.
///
/// The limit counts rows of the query's first table. A query that joins
/// others has to test in its `where` what a join may drop, or a cut of it
/// goes unseen here.
pub fn page<T: Transport>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    mut take: impl FnMut(Row<'_>) -> Result<(), Error>,
) -> Result<Extent, Error> {
    let limit = db.statement(name).and_then(|query| db.limit(query));
    let mut seen = 0u64;
    pages(db, name, args, |row| {
        seen += 1;
        take(row).map(|()| true)
    })?;
    Ok(match limit {
        Some(limit) if seen >= u64::from(limit) => Extent::Cut,
        _ => Extent::Whole,
    })
}

/// Every row of a query. If its limit may have cut them, this fails: a list
/// that lacks some is never taken for the whole one.
pub fn rows<T: Transport>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    take: impl FnMut(Row<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    match page(db, name, args, take)? {
        Extent::Whole => Ok(()),
        Extent::Cut => Err(Error::Capacity),
    }
}

/// Every row of a query that cannot have many, because it asks for the rows
/// of some keys or of a set the store keeps small: at most `most.0` of its
/// first table, and `most.1` that joined tables give for one of them. This
/// fails if the limit is lower than that, and if there are more.
pub fn known<T: Transport>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    most: (usize, usize),
    mut take: impl FnMut(Row<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    let limit = db.statement(name).and_then(|query| db.limit(query));
    if limit.is_some_and(|limit| (limit as usize) < most.0) {
        return Err(Error::Capacity);
    }
    let mut left = most.0.saturating_mul(most.1);
    pages(db, name, args, |row| {
        left = left.checked_sub(1).ok_or(Error::Integrity)?;
        take(row).map(|()| true)
    })
}

/// The first row of a query. The pages behind it are not asked for.
pub fn first<T: Transport, V>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    decode: impl FnOnce(Row<'_>) -> Result<V, Error>,
) -> Result<Option<V>, Error> {
    let (mut decode, mut first) = (Some(decode), None);
    pages(db, name, args, |row| {
        if let Some(decode) = decode.take() {
            first = Some(decode(row)?);
        }
        Ok(false)
    })?;
    Ok(first)
}

/// Give `take` the rows of a query, page after page, until it says of a row
/// that no page behind its own is wanted.
///
/// A list says which rows are asked for, so an empty one asks for none. The
/// store takes no empty list.
fn pages<T: Transport>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    mut take: impl FnMut(Row<'_>) -> Result<bool, Error>,
) -> Result<(), Error> {
    let statement = db.statement(name).ok_or(Error::Integrity)?;
    if args.iter().any(|arg| matches!(arg, Arg::Array([]))) {
        return Ok(());
    }
    let mut next = Continuation::new();
    loop {
        let mut status = Ok(true);
        let page = db
            .query(statement, args, &mut next, &mut |row| {
                if let Ok(more) = status {
                    status = take(row).map(|wanted| more && wanted);
                }
            })
            .map_err(Error::Client)?;
        if !status? || !page.partial {
            return Ok(());
        }
    }
}

/// The row of a query that has at most one.
pub fn singleton<T: Transport, V>(
    db: &mut Writer<'_, T>,
    name: &str,
    args: &[Arg<'_>],
    mut decode: impl FnMut(Row<'_>) -> Result<V, Error>,
) -> Result<Option<V>, Error> {
    let mut seen = None;
    pages(db, name, args, |row| {
        if seen.is_some() {
            return Err(Error::Integrity);
        }
        seen = Some(decode(row)?);
        Ok(true)
    })?;
    Ok(seen)
}
