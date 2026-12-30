//! What the operator sees and says of copies in the store.
use super::{
    super::{
        owner::{Failure, Owner},
        service::{id, uint},
        view::successor,
    },
    report::WHOLE,
    ASKS, COMPLETE, LESS, PART,
};
use crate::{ids::AccountId, ports::Error};
use td_alloc::{BudgetString, BudgetVec};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot::{self, singleton, Extent};

/// How the copy of one account stands.
#[derive(Debug)]
pub struct Row {
    pub account: AccountId,
    /// The address of the session there, and who signs in.
    pub source: BudgetString,
    pub login: BudgetString,
    /// Whether the other server no longer counts for what is here already.
    pub only_new: bool,
    pub run: u64,
    pub running: bool,
    pub state: BudgetString,
    pub there: u64,
    pub here: u64,
    pub failed: u64,
    /// How many messages went to the Trash here, as they were deleted there,
    /// since the owner's agreement to that was last used.
    pub trashed: u64,
    pub started_at: i64,
    /// When any of this changed last.
    pub moved_at: i64,
}

/// What the owner says of a run that is opened.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Terms {
    /// The source is the one of before at another address.
    pub is_moved: bool,
    /// The other server no longer counts for what is here already. The store
    /// opens no other run after that, unless it is to go `back`.
    pub only_new: bool,
    pub back: bool,
    /// So many messages may go to the Trash here, as they were deleted there.
    pub agreed: u64,
}

/// What the last run says of whether all messages there are here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Whole {
    /// They are, and are as they are there or were changed here.
    Yes,
    /// They are, and the report names what is another way there.
    Named,
    /// So many are known not to be, and more may not be.
    Not(u64),
    /// It has not come to its end.
    Unknown,
}

impl Row {
    pub fn whole(&self) -> Whole {
        match &*self.state {
            _ if self.running => Whole::Unknown,
            COMPLETE if self.failed == 0 => Whole::Yes,
            LESS | ASKS if self.failed == 0 => Whole::Named,
            COMPLETE | LESS | ASKS | PART => Whole::Not(self.failed),
            _ => Whole::Unknown,
        }
    }
}

impl Owner<'_> {
    /// Every copy there was, one for each account.
    pub fn copies(&mut self) -> Result<BudgetVec<Row>, Error> {
        let budget = self.store.budget;
        let full = |_| super::CAPACITY;
        self.read(|db| {
            let mut rows = BudgetVec::new(budget).map_err(full)?;
            let mut first = Some([0; 16]);
            while let Some(from) = first.take() {
                let args = [Arg::Value(Value::Bytes(&from))];
                let mut last = from;
                let extent = snapshot::page(db, "copies", &args, |row| {
                    last = id(row, 0)?;
                    let text = |column| match row.get(column) {
                        Some(Value::Text(text)) => BudgetString::copy(budget, text).map_err(full),
                        _ => Err(snapshot::Error::Integrity),
                    };
                    let is = |column| match row.get(column) {
                        Some(Value::Bool(is)) => Ok(is),
                        _ => Err(snapshot::Error::Integrity),
                    };
                    let time = |column| match row.get(column) {
                        Some(Value::Time(time)) => Ok(time),
                        _ => Err(snapshot::Error::Integrity),
                    };
                    let row = Row {
                        account: AccountId::from_bytes(last),
                        source: text(1)?,
                        login: text(2)?,
                        only_new: is(4)?,
                        run: uint(row, 5)?,
                        running: is(6)?,
                        state: text(7)?,
                        there: uint(row, 8)?,
                        here: uint(row, 9)?,
                        failed: uint(row, 10)?,
                        trashed: uint(row, 12)?,
                        started_at: time(13)?,
                        moved_at: time(15)?,
                    };
                    rows.try_push(row).map_err(full)
                })?;
                if extent == Extent::Cut {
                    first = successor(last);
                }
            }
            Ok(rows)
        })
    }

    /// The copy of one account, if there ever was one.
    pub fn copied(&mut self, account: AccountId) -> Result<Option<Row>, Error> {
        let mut rows = self.copies()?;
        let at = rows.iter().position(|row| row.account == account);
        Ok(at.and_then(|at| {
            rows.truncate(at + 1);
            rows.pop()
        }))
    }

    /// Open a run of the copy of `account` on these terms, and end the one
    /// before it. The answer is its number, or none if something was copied
    /// from another source, and the terms do not say that this is the same one.
    pub fn open_copy(
        &mut self,
        account: AccountId,
        source: &str,
        login: &str,
        terms: Terms,
    ) -> Result<Option<u64>, Failure> {
        let Terms {
            is_moved,
            only_new,
            back,
            agreed,
        } = terms;
        let epoch = self.epoch;
        let args = [
            Value::Bytes(account.as_bytes()),
            Value::Text(source),
            Value::Text(login),
            Value::Bool(is_moved),
            Value::Bool(only_new),
            Value::Bool(back),
            Value::Uint(agreed),
            Value::Bytes(epoch.as_bytes()),
        ]
        .map(Arg::Value);
        match self.change(&[("copy_open", &args)]) {
            Err(Failure::Superseded) => return Ok(None),
            done => done?,
        }
        match self.copied(account)? {
            Some(row) if row.running => Ok(Some(row.run)),
            // Somebody ended it again.
            _ => Err(Failure::Superseded),
        }
    }

    /// End the copy of `account`, whether or not its process is still there.
    /// One that failed is over from then on too.
    pub fn close_copy(&mut self, account: AccountId) -> Result<(), Failure> {
        let epoch = self.epoch;
        let args = [account.as_bytes(), epoch.as_bytes()].map(|id| Arg::Value(Value::Bytes(id)));
        self.change(&[("copy_close", &args)])
    }

    /// The report of the last run that came to its end, as far as one ever
    /// goes.
    pub fn copy_report(&mut self, account: AccountId) -> Result<Option<BudgetVec<u8>>, Error> {
        let budget = self.store.budget;
        let full = |_| super::CAPACITY;
        let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
        self.read(|db| {
            let handle = singleton(db, "copy_report", &args, |row| match row.get(0) {
                Some(Value::Null) => Ok(None),
                Some(Value::Blob(handle)) => Ok(Some(*handle)),
                _ => Err(snapshot::Error::Integrity),
            })?;
            let Some(handle) = handle.flatten() else {
                return Ok(None);
            };
            let mut text = BudgetVec::new(budget).map_err(full)?;
            let mut part = BudgetVec::filled(budget, 64 << 10, 0).map_err(full)?;
            loop {
                let read = db.blob_read(&handle, text.len() as u64, &mut part);
                let read = read.map_err(snapshot::Error::Client)?;
                let Some(part @ [_, ..]) = part.get(..read).filter(|_| text.len() < WHOLE) else {
                    return Ok(Some(text));
                };
                text.try_extend_from_slice(part).map_err(full)?;
            }
        })
    }
}
