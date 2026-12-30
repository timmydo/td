//! What a service process works under: its store, and what the selected
//! configuration says to every service.
use super::{view::successor, ConnectError, MailSchema, RoleSocket};
use crate::{
    ids::{AccountId, MailboxId, StoreEpoch, ThreadId},
    ports::Error,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use td_alloc::Budget;
use td_crypto::SystemEntropy;
use td_db_client::{
    client::{self, Refusal},
    wire::{AbortReason, Arg, Row, WireError},
    Transport, TransportError,
};
use td_db_types::Value;
use td_mta_schema::{
    abort,
    snapshot::{self, singleton, Extent},
    write::{Role, Writer},
};

/// How old a snapshot may get before the store ends it, which may have a
/// lower limit of its own.
const SNAPSHOT_MS: u32 = 60_000;

/// The configuration a process loaded. The store refuses its reads and
/// writes once another one is selected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Selection {
    pub generation: u64,
    pub version: [u8; 16],
}

/// What each account may hold: nothing by default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Quotas {
    pub body_bytes: u64,
    pub blob_count: u64,
    /// Of the body bytes, those of uploads no message uses yet.
    pub upload_bytes: u64,
    /// What it handed in to be sent, until it is over for everybody and no
    /// report about it is owed.
    pub queue_bytes: u64,
    pub queue_submissions: u64,
}

/// Where the store is, and what talking to it may use.
#[derive(Clone, Copy)]
pub struct Store<'a> {
    pub schema: &'a MailSchema,
    /// The store server's run directory.
    pub run: &'a Path,
    pub budget: &'a Budget,
}

impl<'a> Store<'a> {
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
}

impl Store<'_> {
    /// Whether it takes this program's connections and answers. It need not
    /// be set up.
    pub fn answers(&self, end: Instant) -> Result<(), Error> {
        let mut entropy = SystemEntropy::try_new()?;
        epoch(&mut self.connect(Role::Owner, end, &mut entropy)?).map(drop)
    }
}

/// Read in one snapshot of the store with `epoch`.
pub(super) fn at_epoch<T: Transport, V>(
    db: &mut Writer<'_, T>,
    epoch: StoreEpoch,
    read: impl FnOnce(&mut Writer<'_, T>) -> Result<V, snapshot::Error>,
) -> Result<V, Error> {
    snapshot::service(db, SNAPSHOT_MS, epoch.as_bytes(), read).map_err(read_error)
}

/// What tells this store from every other, none before it is set up.
pub(super) fn epoch<T: Transport>(db: &mut Writer<'_, T>) -> Result<Option<StoreEpoch>, Error> {
    db.begin(SNAPSHOT_MS).map_err(client_error)?;
    let epoch = singleton(db, "store_epoch", &[], |row| id(row, 0)).map_err(read_error)?;
    db.end().map_err(client_error)?;
    Ok(epoch.map(StoreEpoch::from_bytes))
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
    pub store: Store<'a>,
    pub epoch: StoreEpoch,
    pub selection: Selection,
    pub quotas: Quotas,
}

impl<'a> std::ops::Deref for Service<'a> {
    type Target = Store<'a>;
    fn deref(&self) -> &Store<'a> {
        &self.store
    }
}

impl Service<'_> {
    /// The configuration selected by now.
    pub(super) fn selected<T: Transport>(
        &self,
        db: &mut Writer<'_, T>,
    ) -> Result<Selection, Error> {
        at_epoch(db, self.epoch, |db| {
            selection(db)?.ok_or(snapshot::Error::Integrity)
        })
    }

    /// Whether another configuration is selected by now, or the store is
    /// another one: a restored store has a new epoch.
    pub(super) fn superseded<T: Transport>(&self, db: &mut Writer<'_, T>) -> Result<bool, Error> {
        match self.selected(db) {
            Ok(selection) => Ok(selection != self.selection),
            Err(Error::Conflict) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Read in one snapshot of the store, under the selected configuration.
    pub(super) fn read<T: Transport, V>(
        &self,
        db: &mut Writer<'_, T>,
        read: impl FnOnce(&mut Writer<'_, T>) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        at_epoch(db, self.epoch, |db| {
            if selection(db)? == Some(self.selection) {
                read(db).map(Some)
            } else {
                Ok(None)
            }
        })?
        .ok_or(Error::Forbidden)
    }

    /// How old a snapshot gets before the reader takes a new one. Of the time
    /// the store gives it a third is left, for what was begun in it.
    pub(super) fn serves<T: Transport>(db: &Writer<'_, T>) -> Duration {
        Duration::from_millis(db.snapshot_ms().min(SNAPSHOT_MS).into()) * 2 / 3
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
        ConnectError::Local(Error::Io { .. }) => Error::Busy,
        ConnectError::Local(error) => error,
        ConnectError::Hello(error) => client_error(error),
    }
}

/// What a caller does about each refusal of the store: [`Error::Busy`] may
/// succeed if tried again, [`Error::Capacity`] if less is asked for, and
/// [`Error::Corrupt`] says that the store is not as this program expects.
pub(super) fn client_error(error: client::Error) -> Error {
    use client::Error as E;
    match error {
        E::Send(error) | E::Receive(error) => match error {
            TransportError::TimedOut => Error::Deadline,
            TransportError::Closed | TransportError::Failed(_) => Error::Busy,
        },
        // Nothing was sent: it is larger than one request may be, or wrong.
        E::Request(WireError::Space | WireError::TooLong | WireError::Range(_)) => Error::Capacity,
        E::Request(_) => Error::Invalid,
        E::Protocol(_) => Error::Corrupt,
        E::Refused(refusal) => match refusal {
            Refusal::Deadline => Error::Deadline,
            Refusal::TooLarge => Error::Capacity,
            // Denied to every client of this role, not to a device.
            Refusal::Denied | Refusal::Corrupt { .. } => Error::Corrupt,
            // The operator or a restart ends these.
            Refusal::Busy | Refusal::Fatal | Refusal::Barrier => Error::Busy,
            Refusal::SchemaChanged => Error::Schema,
        },
        E::Aborted(reason) => aborted(reason),
        E::Closed => Error::Busy,
    }
}

/// Whether what failed may succeed later although neither the program nor its
/// configuration changes.
pub(super) fn transient(error: Error) -> bool {
    matches!(error, Error::Busy | Error::Deadline | Error::Capacity)
}

/// The same for a transaction, a query or an upload that was stopped.
pub(super) fn aborted(reason: AbortReason) -> Error {
    match reason {
        AbortReason::Constraint(abort::QUOTA) => Error::Quota,
        AbortReason::Constraint(abort::MISSING) => Error::NotFound,
        AbortReason::Constraint(abort::POLICY | abort::UNAUTHENTICATED) => Error::Forbidden,
        AbortReason::Constraint(abort::CONFLICT | abort::EPOCH) | AbortReason::EpochChanged => {
            Error::Conflict
        }
        AbortReason::Constraint(abort::CAPACITY)
        | AbortReason::Budget
        | AbortReason::Footprint
        | AbortReason::Handles => Error::Capacity,
        AbortReason::Constraint(_) => Error::Corrupt,
        AbortReason::Deadline => Error::Deadline,
        // A full store grows or reclaims room. The others end with the
        // operation, its uploads or what else the store is doing.
        AbortReason::Space
        | AbortReason::Invalid
        | AbortReason::Expired
        | AbortReason::Abandoned
        | AbortReason::Mismatch
        | AbortReason::ReadBudget => Error::Busy,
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
    known_sequence(db, account)?.ok_or(snapshot::Error::Integrity)
}

/// The same, or none if the store shows no such account.
pub(super) fn known_sequence<T: Transport>(
    db: &mut Writer<'_, T>,
    account: AccountId,
) -> Result<Option<u64>, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
    singleton(db, "account_state", &args, |row| {
        // Its history does not begin behind its end.
        sequence_within(row, 1, uint(row, 0)?)?;
        uint(row, 0)
    })
}

/// Every row of a query that lists an account's folders by id, a page at a
/// time.
pub(super) fn folders<T: Transport>(
    db: &mut Writer<'_, T>,
    name: &str,
    account: AccountId,
    mut take: impl FnMut(Row<'_>) -> Result<(), snapshot::Error>,
) -> Result<(), snapshot::Error> {
    let mut first = [0; 16];
    loop {
        let mut last = first;
        let args = [Value::Bytes(account.as_bytes()), Value::Bytes(&first)].map(Arg::Value);
        let extent = snapshot::page(db, name, &args, |row| {
            last = id(row, 0)?;
            take(row)
        })?;
        match successor(last) {
            Some(next) if extent != Extent::Whole => first = next,
            _ => return Ok(()),
        }
    }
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

/// The thread of the nearest message that one with these anchors refers to.
pub(super) fn thread<T: Transport>(
    db: &mut Writer<'_, T>,
    account: AccountId,
    old: u64,
    anchors: &[String],
) -> Result<Option<ThreadId>, snapshot::Error> {
    for anchor in anchors {
        let args = [Value::Bytes(account.as_bytes()), Value::Text(anchor)].map(Arg::Value);
        let found = singleton(db, "thread_anchor", &args, |row| {
            for column in 2..=4 {
                sequence_within(row, column, old)?;
            }
            id(row, 1).map(ThreadId::from_bytes)
        })?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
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
