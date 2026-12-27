//! What changed in an account since a state its reader still holds.
use super::View;
use crate::{
    format::{ObjectType, Sequence},
    jmap_changes::{self, Cursor, History, Page},
    ports::{Change, ChangeAction, ChangeCursor, ChangeRecord, ChangeStep, Error, ViewIdentity},
    sync::{DataState, DataType},
    tddb::service::{id, uint},
};
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mta_schema::snapshot::{self, Extent};

/// The most rows of a page of changes.
const PAGE: usize = 128;
/// The most records one answer reads. A reader further behind asks again.
const POLLS: usize = 4096;

struct Changes<'v, 'a, 's> {
    view: &'v mut View<'a, 's>,
    page: [Option<ChangeRecord>; PAGE],
    /// The next record of the page.
    next: usize,
    /// The page is the last one.
    last: bool,
}

impl View<'_, '_> {
    /// Changes after `since`, merged for each object and ended between two
    /// transactions.
    pub(crate) fn changes(
        &mut self,
        kind: DataType,
        since: DataState,
        maximum: usize,
        before_poll: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Page, jmap_changes::Error> {
        let mut changes = Changes {
            view: self,
            page: [None; PAGE],
            next: 0,
            last: false,
        };
        let mut cursor = Cursor::new(&mut changes, kind, since, maximum)?;
        for _ in 0..POLLS {
            before_poll()?;
            if cursor.poll()? {
                return cursor.finish();
            }
        }
        cursor.stop()?;
        cursor.finish()
    }

    fn change_page(
        &mut self,
        after: ChangeCursor,
        kind: ObjectType,
        page: &mut [Option<ChangeRecord>; PAGE],
    ) -> Result<bool, snapshot::Error> {
        let last = self.last();
        let args = [
            Value::Bytes(self.identity.account.as_bytes()),
            Value::Uint(kind.tag().into()),
            Value::Uint(after.sequence.number()),
            Value::Uint(after.operation.into()),
        ]
        .map(Arg::Value);
        *page = [None; PAGE];
        let mut free = page.iter_mut();
        let extent = snapshot::page(self.db, "change_page", &args, |row| {
            let slot = free.next().ok_or(snapshot::Error::Integrity)?;
            let read = record(row)?;
            if read.change.kind != kind || read.cursor.sequence.number() > last {
                return Err(snapshot::Error::Integrity);
            }
            *slot = Some(read);
            Ok(())
        })?;
        Ok(extent == Extent::Whole)
    }
}

fn record(row: Row<'_>) -> Result<ChangeRecord, snapshot::Error> {
    let integrity = snapshot::Error::Integrity;
    let kind = u16::try_from(uint(row, 4)?).map_err(|_| integrity)?;
    Ok(ChangeRecord {
        cursor: ChangeCursor {
            sequence: Sequence::from_u64(uint(row, 0)?),
            operation: u32::try_from(uint(row, 1)?).map_err(|_| integrity)?,
        },
        change: Change {
            kind: ObjectType::from_tag(kind).map_err(|_| integrity)?,
            id: id(row, 3)?,
            action: match uint(row, 2)? {
                1 => ChangeAction::Created,
                2 => ChangeAction::Updated,
                3 => ChangeAction::Destroyed,
                _ => return Err(integrity),
            },
        },
    })
}

impl History for Changes<'_, '_, '_> {
    fn history_identity(&self) -> ViewIdentity {
        self.view.identity()
    }

    fn check_history(&mut self) -> Result<(), Error> {
        self.view.check()
    }

    fn read_change(&mut self, after: ChangeCursor, kind: ObjectType) -> Result<ChangeStep, Error> {
        let mut record = self.page.get(self.next).copied().flatten();
        if record.is_none() && !self.last {
            self.view.fresh()?;
            let page = &mut self.page;
            self.last = self.view.keep(|view| view.change_page(after, kind, page))?;
            self.next = 0;
            record = self.page.first().copied().flatten();
        }
        Ok(record.map_or(ChangeStep::Complete, |record| {
            self.next += 1;
            ChangeStep::Record(record)
        }))
    }
}
