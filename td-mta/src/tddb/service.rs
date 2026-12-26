//! What a service process works under: its store, and what the selected
//! configuration says to every service.
use super::{ConnectError, MailSchema, RoleSocket};
use crate::{
    ids::{AccountId, MailboxId, StoreEpoch},
    ports::Error,
};
use std::{path::Path, time::Instant};
use td_alloc::Budget;
use td_crypto::SystemEntropy;
use td_db_client::{
    client::{self, Refusal},
    wire::{Arg, Row},
    Transport, TransportError,
};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, singleton},
    write::{Role, Writer},
};

/// How old a snapshot may get before the store ends it.
const SNAPSHOT_MS: u32 = 60_000;

/// The configuration a process loaded. The store refuses its reads and
/// writes once another one is selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Selection {
    pub generation: u64,
    pub version: [u8; 16],
}

/// What each account may hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Quotas {
    pub body_bytes: u64,
    pub blob_count: u64,
}

/// The configuration selected by now, none if there never was one.
pub(super) fn selection<T: Transport>(
    db: &mut Writer<'_, T>,
) -> Result<Option<Selection>, snapshot::Error> {
    singleton(db, "selection_state", &[], |row| {
        if row.get(1) == Some(Value::Null) {
            return Ok(None);
        }
        Ok(Some(Selection {
            generation: uint(row, 0)?,
            version: id(row, 1)?,
        }))
    })?
    .ok_or(snapshot::Error::Integrity)
}

#[derive(Clone, Copy)]
pub struct Service<'a> {
    pub schema: &'a MailSchema,
    /// The store server's run directory.
    pub run: &'a Path,
    pub budget: &'a Budget,
    pub epoch: StoreEpoch,
    pub selection: Selection,
    pub quotas: Quotas,
}

impl<'a> Service<'a> {
    /// A connection for one job, which ends at `job`.
    pub(super) fn connect(
        &self,
        role: Role,
        job: Instant,
        entropy: &mut SystemEntropy,
    ) -> Result<Writer<'a, RoleSocket>, Error> {
        self.schema
            .connect(self.run, role, job, self.budget, entropy)
            .map(|(db, _)| db)
            .map_err(connect_error)
    }

    /// Read in one snapshot of the store, under the selected configuration.
    pub(super) fn read<T: Transport, V>(
        &self,
        db: &mut Writer<'_, T>,
        read: impl FnOnce(&mut Writer<'_, T>) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        snapshot::service(db, SNAPSHOT_MS, self.epoch.as_bytes(), |db| {
            let selected = singleton(db, "selection_state", &[], |row| {
                Ok(row.get(0) == Some(Value::Uint(self.selection.generation))
                    && row.get(1) == Some(Value::Bytes(&self.selection.version)))
            })?;
            match selected {
                Some(true) => read(db).map(Some),
                Some(false) => Ok(None),
                None => Err(snapshot::Error::Integrity),
            }
        })
        .map_err(read_error)?
        .ok_or(Error::Forbidden)
    }

    /// Read on in the present state of the store, and in as much of it as a
    /// new snapshot shows. False if another configuration is selected.
    pub(super) fn renew<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
    ) -> Result<bool, snapshot::Error> {
        snapshot::renew(db, SNAPSHOT_MS, self.epoch.as_bytes())?;
        Ok(selection(db)? == Some(self.selection))
    }
}

/// An unreachable store is a temporary state: its server restarts by
/// itself.
fn connect_error(error: ConnectError) -> Error {
    match error {
        ConnectError::Local(
            error @ (Error::Capacity
            | Error::Deadline
            | Error::Entropy
            | Error::Crypto
            | Error::Corrupt),
        ) => error,
        ConnectError::Local(_) => Error::Busy,
        ConnectError::Hello(error) => client_error(error),
    }
}

pub(super) fn client_error(error: client::Error) -> Error {
    use client::Error as E;
    match error {
        E::Send(TransportError::TimedOut)
        | E::Receive(TransportError::TimedOut)
        | E::Refused(Refusal::Deadline) => Error::Deadline,
        E::Refused(Refusal::Denied) => Error::Forbidden,
        E::Refused(Refusal::Corrupt { .. }) | E::Protocol(_) => Error::Corrupt,
        E::Request(_) | E::Refused(Refusal::TooLarge) => Error::Invalid,
        _ => Error::Busy,
    }
}

pub(super) fn read_error(error: snapshot::Error) -> Error {
    match error {
        snapshot::Error::Uninitialized | snapshot::Error::Epoch => Error::Conflict,
        snapshot::Error::Blocked => Error::Busy,
        snapshot::Error::Integrity => Error::Corrupt,
        snapshot::Error::Capacity => Error::Capacity,
        snapshot::Error::Client(error) => client_error(error),
    }
}

pub(super) fn capacity<E>(_: E) -> snapshot::Error {
    snapshot::Error::Capacity
}

/// The number of an account's last change.
pub(super) fn sequence<T: Transport>(
    db: &mut Writer<'_, T>,
    account: AccountId,
) -> Result<u64, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
    singleton(db, "account_state", &args, |row| uint(row, 0))?.ok_or(snapshot::Error::Integrity)
}

/// The folder with `role`, changed no later than `sequence`.
pub(super) fn role_mailbox<T: Transport>(
    db: &mut Writer<'_, T>,
    account: AccountId,
    sequence: u64,
    role: &str,
) -> Result<Option<MailboxId>, snapshot::Error> {
    let args = [Value::Bytes(account.as_bytes()), Value::Text(role)].map(Arg::Value);
    singleton(db, "role_mailboxes", &args, |row| {
        sequence_within(row, 1, sequence)?;
        id(row, 0).map(MailboxId::from_bytes)
    })
}

pub(super) fn id(row: Row<'_>, column: usize) -> Result<[u8; 16], snapshot::Error> {
    match row.get(column) {
        Some(Value::Bytes(bytes)) => bytes.try_into().map_err(|_| snapshot::Error::Integrity),
        _ => Err(snapshot::Error::Integrity),
    }
}

pub(super) fn uint(row: Row<'_>, column: usize) -> Result<u64, snapshot::Error> {
    match row.get(column) {
        Some(Value::Uint(value)) => Ok(value),
        _ => Err(snapshot::Error::Integrity),
    }
}

/// The change that made a row, which the snapshot's `last` one covers.
pub(super) fn sequence_within(
    row: Row<'_>,
    column: usize,
    last: u64,
) -> Result<u64, snapshot::Error> {
    uint(row, column)
        .ok()
        .filter(|changed| *changed <= last)
        .ok_or(snapshot::Error::Integrity)
}
