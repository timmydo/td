//! What was deleted there since it was copied goes to the Trash here, unless
//! somebody changed it here. The copy never deletes it, and may not: whatever
//! the other server says, a person can bring it all back.
//!
//! A message is taken for deleted only if that server says of its id that
//! there is none, and if the messages that it has by their ids are as many as
//! it says that there are in all. That it does not list one says nothing. If
//! more than a small share of what was copied would go, none does until the
//! owner agrees: a server that was emptied says the same.
use super::{
    amend::Wish, insist, report::Report, Halt, Here, Noted, Present, Run, CAPACITY, EMAIL,
};
use crate::{
    copying::{Is, Remote, Room, Source},
    ports::Error,
    tddb::{
        change::Id,
        service::{folders, id},
        RoleSocket,
    },
};
use td_alloc::{BudgetMap, BudgetString, BudgetVec};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, Extent},
    write::Writer,
};

/// One in so many of the messages that were copied may go to the Trash until
/// the owner is asked, and always so many (`td-mta-schema/LIMITS.md`).
pub(super) const SHARE: u64 = 20;
pub(super) const FEW: u64 = 20;

/// Why a message that is to go to the Trash does not.
const AWAY: &str = "was deleted there, and the Trash here is not there any more";

/// What the store says of the Trash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Sum {
    /// So many messages went there since the owner's agreement was last used.
    gone: u64,
    /// So many more may go, as the owner agreed.
    agreed: u64,
}

/// What the other server says of all messages that have a receipt.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Said {
    pub all: u64,
    pub there: u64,
    pub gone: u64,
}

/// What is to become of a message that is gone there.
enum Fate {
    /// It goes to the Trash, out of these folders.
    Goes(Noted, BudgetVec<Id>),
    /// It is in the Trash already.
    Lies,
    /// It was changed here since it was copied, and stays.
    Edited,
    /// It was deleted here.
    Away,
}

/// How many messages went or would go out of each folder.
type From = BudgetMap<Id, u64>;

/// One more goes out of each of these.
fn count(from: &mut From, folders: &[Id]) -> Result<(), Error> {
    for folder in folders {
        match from.get_mut(folder) {
            Some(count) => *count += 1,
            None => {
                from.try_insert(*folder, 1).map_err(full)?;
            }
        }
    }
    Ok(())
}

fn full(_: td_alloc::BudgetError) -> Error {
    Error::Capacity
}

impl Run<'_> {
    /// Ask of every message that has a receipt whether it is still there, and
    /// give `see` those of each request that are not, as long as it says yes.
    pub(super) fn receipts(
        &self,
        source: &mut Source<impl Remote>,
        room: &mut Room<'_>,
        mut see: impl FnMut(&[&str]) -> Result<bool, Halt>,
    ) -> Result<Said, Halt> {
        let budget = self.copy.store.budget;
        let mut said = Said::default();
        let mut after = BudgetString::new(budget).map_err(full)?;
        let mut batch = source.batch();
        loop {
            let (page, extent) = self.patiently(|| {
                self.read(|db, _| {
                    let mut page = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
                    let args = [
                        Value::Bytes(self.copy.account.as_bytes()),
                        Value::Uint(EMAIL),
                        Value::Text(&after),
                    ]
                    .map(Arg::Value);
                    let extent = snapshot::page(db, "copied_page", &args, |row| {
                        let Some(Value::Text(source)) = row.get(0) else {
                            return Err(snapshot::Error::Integrity);
                        };
                        let source = BudgetString::copy(budget, source).map_err(|_| CAPACITY)?;
                        page.try_push(source).map_err(|_| CAPACITY)
                    })?;
                    Ok((page, extent))
                })
            })?;
            let mut ids = BudgetVec::new(budget).map_err(full)?;
            for id in &page {
                ids.try_push(&**id).map_err(full)?;
            }
            let mut rest = ids.as_slice();
            while !rest.is_empty() {
                let find = |source: &mut Source<_>, limit| {
                    source.find(rest.get(..limit).unwrap_or(rest), room)
                };
                let answer = insist(source, &mut batch, find)?;
                let mut gone = BudgetVec::new(budget).map_err(full)?;
                for (id, is) in rest.iter().zip(&answer) {
                    match is {
                        Is::There => said.there += 1,
                        Is::Gone => gone.try_push(*id).map_err(full)?,
                        Is::Unsaid => {}
                    }
                }
                said.all += answer.len() as u64;
                said.gone += gone.len() as u64;
                if !gone.is_empty() && !see(&gone)? {
                    return Ok(said);
                }
                rest = rest.get(answer.len()..).unwrap_or_default();
                self.moving()?;
            }
            match page.last() {
                Some(last) if extent == Extent::Cut => {
                    after = BudgetString::copy(budget, last).map_err(full)?;
                }
                _ => return Ok(said),
            }
        }
    }

    /// Put into the Trash here what was deleted there. This comes behind the
    /// passes, which counted `said`.
    pub(super) fn follow_gone(
        &self,
        source: &mut Source<impl Remote>,
        room: &mut Room<'_>,
        said: Said,
    ) -> Result<(), Halt> {
        if said.gone == 0 {
            return Ok(());
        }
        let budget = self.copy.store.budget;
        let (mut goes, mut lies) = (0u64, 0u64);
        let mut from = From::new(budget).map_err(full)?;
        self.receipts(source, room, |ids| {
            let fates = self.fates(ids)?;
            for (id, fate) in ids.iter().zip(&fates) {
                match fate {
                    Fate::Goes(_, folders) => {
                        goes += 1;
                        count(&mut from, folders)?;
                    }
                    Fate::Lies => lies += 1,
                    Fate::Edited => self.stays(
                        id,
                        "was deleted there, and was changed here since it was copied",
                    )?,
                    Fate::Away => {}
                }
            }
            Ok(true)
        })?;
        let mut report = self.gone.try_borrow_mut().map_err(|_| Error::Busy)?;
        if lies > 0 {
            report.line(format_args!(
                "{lies} messages that were deleted there are in the Trash here already"
            ));
        }
        if goes == 0 {
            return Ok(());
        }
        if self.trash()?.is_none() {
            report.line(format_args!(
                "{goes} messages were deleted there, and stay here: no folder here has the role \
                 of the Trash"
            ));
            self.less(1);
            return Ok(());
        }
        let Sum { gone, agreed } = self.patiently(|| self.sum())?;
        // What is long gone makes the account no larger.
        let may = FEW.max(said.there.saturating_add(goes) / SHARE);
        let by_word = goes <= agreed;
        if !by_word && gone.saturating_add(goes) > may {
            self.asks.set(true);
            report.line(format_args!(
                "{goes} messages were deleted there, and would go to the Trash here. None did: \
                 with {gone} that went there since you last agreed, that is more than {may}. \
                 If it is right, repeat account-copy with --trash {goes}"
            ));
            self.name(&mut report, &from)?;
            report.line(format_args!(
                "to see which, compare these folders in td-mail with the same ones there: what \
                 is here and not there would go"
            ));
            return Ok(());
        }
        // Each is asked about once more, right before it goes. Those that are
        // more by then wait for the next run.
        let (mut moved, mut left) = (0u64, goes);
        let mut from = From::new(budget).map_err(full)?;
        let into = |present: &Present, _: &[Id]| {
            let Some(trash) = present.trash else {
                return Ok(None);
            };
            let mut only = BudgetVec::new(budget).map_err(full)?;
            only.try_push(trash).map_err(full)?;
            Ok(Some(only))
        };
        let wish = Wish {
            folders: &into,
            keeps: false,
            flags: None,
        };
        self.receipts(source, room, |ids| {
            let fates = self.fates(ids)?;
            let most = usize::try_from(left).unwrap_or(usize::MAX);
            let now = || {
                let all = ids.iter().zip(&fates).filter_map(|(id, fate)| match fate {
                    Fate::Goes(noted, folders) => Some((id, noted, folders)),
                    Fate::Lies | Fate::Edited | Fate::Away => None,
                });
                all.take(most)
            };
            let more = now().count() as u64;
            left -= more;
            if self.trash()?.is_none() {
                for (id, ..) in now() {
                    self.stays(id, AWAY)?;
                }
                return Ok(left > 0);
            }
            // Rather too many are counted than too few if the run is cut off.
            self.sum_up(more, by_word)?;
            for (id, noted, folders) in now() {
                match self.patiently(|| self.amend(id, *noted, &wish)) {
                    Ok(Here::As) if self.trash()?.is_some() => {
                        moved += 1;
                        count(&mut from, folders)?;
                    }
                    Ok(Here::As) => self.stays(id, AWAY)?,
                    // Somebody was faster.
                    Ok(_) => {}
                    Err(Halt::Store(Error::Capacity)) => self.stays(
                        id,
                        "was deleted there, and there was no memory to put it into the Trash",
                    )?,
                    Err(halt) => return Err(halt),
                }
                self.moving()?;
            }
            Ok(left > 0)
        })?;
        if moved == 0 {
            return Ok(());
        }
        report.line(format_args!(
            "{moved} messages were deleted there, and went to the Trash here"
        ));
        self.name(&mut report, &from)
    }

    /// What the store says of the Trash now.
    fn sum(&self) -> Result<Sum, Error> {
        let args = [
            Value::Bytes(self.copy.account.as_bytes()),
            Value::Uint(self.copy.run),
        ]
        .map(Arg::Value);
        let sum = self.read(|db, _| {
            snapshot::singleton(db, "copy_trash", &args, |row| {
                let (Some(Value::Uint(gone)), Some(Value::Uint(agreed))) = (row.get(0), row.get(1))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                Ok(Sum { gone, agreed })
            })
        })?;
        sum.ok_or(Error::NotFound)
    }

    /// Count `more` that are about to go there. The store takes them off what
    /// the owner agreed to if they go by that word, or adds them to what went.
    fn sum_up(&self, more: u64, by_word: bool) -> Result<(), Halt> {
        if more == 0 {
            return Ok(());
        }
        let old = self.patiently(|| self.sum())?;
        self.patiently(|| {
            let args = [
                Value::Bytes(self.copy.account.as_bytes()),
                Value::Uint(self.copy.run),
                Value::Uint(old.gone),
                Value::Uint(old.agreed),
                Value::Uint(more),
                Value::Bool(by_word),
                Value::Bytes(self.copy.epoch.as_bytes()),
            ]
            .map(Arg::Value);
            match self.say("copy_trashes", &args) {
                // It was counted, and the answer was lost.
                Err(_) if self.sum()? != old => Ok(()),
                done => done,
            }
        })
    }

    /// Say how many messages of each folder that is about.
    fn name(&self, report: &mut Report, from: &From) -> Result<(), Halt> {
        let budget = self.copy.store.budget;
        let names = self.patiently(|| {
            self.read(|db, _| {
                let mut names = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
                folders(db, "mailbox_list", self.copy.account, |row| {
                    let folder = id(row, 0)?;
                    let Some(Value::Text(name)) = row.get(1) else {
                        return Err(snapshot::Error::Integrity);
                    };
                    if let Some(count) = from.get(&folder) {
                        let name = BudgetString::copy(budget, name).map_err(|_| CAPACITY)?;
                        names.try_push((name, *count)).map_err(|_| CAPACITY)?;
                    }
                    Ok(())
                })?;
                Ok(names)
            })
        })?;
        for (name, count) in &names {
            report.line(format_args!("- {count} of them out of {:?}", &**name));
        }
        Ok(())
    }

    /// Say of a message that was deleted there why it stays where it is.
    fn stays(&self, id: &str, why: &str) -> Result<(), Error> {
        let mut report = self.messages.try_borrow_mut().map_err(|_| Error::Busy)?;
        report.line(format_args!("message {id:?} {why}: it stays"));
        self.less(1);
        Ok(())
    }

    /// The Trash here, as it was seen last.
    fn trash(&self) -> Result<Option<Id>, Error> {
        let present = self.present.try_borrow().map_err(|_| Error::Busy)?;
        Ok(present.trash)
    }

    /// What is to become here of messages that are gone there.
    fn fates(&self, ids: &[&str]) -> Result<BudgetVec<Fate>, Halt> {
        let budget = self.copy.store.budget;
        let trash = self.trash()?;
        self.patiently(|| {
            self.read(|db: &mut Writer<'_, RoleSocket>, last| {
                let mut fates = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
                for noted in &self.noted(db, EMAIL, ids)? {
                    let fate = match noted {
                        None => Fate::Away,
                        Some(noted) => {
                            let (folders, is_as_left) = self.stands(db, noted, last)?;
                            match (folders.as_slice(), is_as_left) {
                                ([], _) => Fate::Away,
                                ([one], _) if Some(*one) == trash => Fate::Lies,
                                (_, false) => Fate::Edited,
                                _ => Fate::Goes(*noted, folders),
                            }
                        }
                    };
                    fates.try_push(fate).map_err(|_| CAPACITY)?;
                }
                Ok(fates)
            })
        })
    }
}
