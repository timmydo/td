//! The folders of an account that is copied: which one here is which one
//! there, and what of them is to change.
use super::{note, Copy, Halt, Noted, Run, CAPACITY, FOLDER, PAUSE};
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    copying::{Error as Other, Folder, Remote, Room, Source},
    mailbox_name,
    ports::{Clock, Error},
    tddb::{
        change::{Calls, Id},
        service::{folders, id, uint},
        RoleSocket,
    },
};
use std::time::Instant;
use td_alloc::{Budget, BudgetMap, BudgetString, BudgetVec};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot,
    write::{Role, Writer},
};

/// Why the folders there cannot be the folders here. Nothing is lost: the
/// copy goes on when it is started again after the owner has changed that.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unfit {
    /// A folder that was made here has the name of another one there.
    Taken,
    /// There would be more folders than an account may have.
    Full,
    /// A name that no folder here may have.
    Name,
}

/// A folder here.
struct Here {
    id: Id,
    name: BudgetString,
    parent: Option<Id>,
    role: Option<BudgetString>,
    order: u64,
    subscribed: bool,
    /// Whether it is one that is there.
    copied: bool,
    /// The id that it had there until it was deleted there.
    gone: Option<BudgetString>,
}

/// The ids of the folders there.
type There<'a> = BudgetMap<&'a str, ()>;

impl Here {
    fn has_role(&self, role: Option<&str>) -> bool {
        role.is_some() && self.role.as_deref() == role
    }
}

/// How a folder is to be here.
#[derive(Debug, Eq, PartialEq)]
struct Place<'a> {
    /// None if it is to be made.
    id: Option<Id>,
    role: Option<&'a str>,
    /// The folder that has this role until then.
    bared: Option<Id>,
}

/// Where a folder of this `name` and `role` in `parent` goes. `noted` is what
/// it was here, and `there` says which roles folders there have.
fn place<'a>(
    here: &'a [Here],
    noted: Option<Id>,
    (name, parent, role): (&str, Option<Id>, Option<&'a str>),
    there: impl Fn(&str) -> bool,
    most: usize,
) -> Result<Place<'a>, Unfit> {
    let own = |one: &&Here| !one.copied;
    // One with the role of another folder there is that folder's.
    let free = |one: &Here| !one.copied && !one.role.as_deref().is_some_and(&there);
    let named = |one: &&Here| one.parent == parent && &*one.name == name && free(one);
    let found = here.iter().find(|one| Some(one.id) == noted);
    let found = found.or_else(|| here.iter().filter(own).find(|one| one.has_role(role)));
    let found = found.or_else(|| here.iter().find(named));
    let id = found.map(|one| one.id);
    if here.iter().any(|one| Some(one.id) != id && named(&one)) {
        return Err(Unfit::Taken);
    }
    if id.is_none() && here.len() >= most {
        return Err(Unfit::Full);
    }
    // It keeps one that it has here and that no folder there has.
    let kept = found.and_then(|one| one.role.as_deref());
    let role = role.or(kept.filter(|role| !there(role)));
    let bared = here
        .iter()
        .find(|one| Some(one.id) != id && one.has_role(role));
    Ok(Place {
        id,
        role,
        bared: bared.map(|one| one.id),
    })
}

/// The order in which each folder comes behind the one it lies in.
fn order(budget: &Budget, list: &[Folder<'_>]) -> Result<BudgetVec<usize>, Halt> {
    let wrong = Halt::There(Other::Answer("folders"));
    let full = |_| Halt::Store(Error::Capacity);
    let mut ids = BudgetMap::new(budget).map_err(full)?;
    let mut names = BudgetMap::new(budget).map_err(full)?;
    let mut roles = BudgetMap::new(budget).map_err(full)?;
    for (at, one) in list.iter().enumerate() {
        let twice = ids.try_insert(one.id, at).map_err(full)?.is_some()
            || names
                .try_insert((one.parent, one.name), ())
                .map_err(full)?
                .is_some();
        let role = match one.role {
            Some(role) => roles.try_insert(role, ()).map_err(full)?.is_some(),
            None => false,
        };
        if twice || role {
            return Err(wrong);
        }
    }
    let mut order = BudgetVec::new(budget).map_err(full)?;
    let mut listed = BudgetVec::filled(budget, list.len(), false).map_err(full)?;
    let mut chain = BudgetVec::new(budget).map_err(full)?;
    for (at, one) in list.iter().enumerate() {
        let mut next = Some((at, one));
        while let Some((at, one)) = next {
            if listed.get(at).copied().unwrap_or(true) {
                break;
            }
            // More of them than there are lie in themselves.
            if chain.len() >= list.len() {
                return Err(wrong);
            }
            chain.try_push(at).map_err(full)?;
            next = match one.parent {
                None => None,
                Some(parent) => {
                    let at = *ids.get(&parent).ok_or(wrong)?;
                    Some((at, list.get(at).ok_or(wrong)?))
                }
            };
        }
        while let Some(at) = chain.pop() {
            *listed.get_mut(at).ok_or(wrong)? = true;
            order.try_push(at).map_err(full)?;
        }
    }
    Ok(order)
}

/// Whether a folder here may have this name.
fn allowed(name: &str, end: Instant) -> Result<bool, Error> {
    let clock = RuntimeClock::new();
    let deadline = clock.deadline_before(end)?;
    let mut meter = Meter::new(deadline, crate::search_index::MESSAGE);
    let mut work = td_mime::nfc::HeaderBudget::new();
    let mut scratch = td_mime::nfc::Scratch::new();
    let now = || Ok(clock.sample()?.monotonic);
    match mailbox_name::valid(name, &mut meter, &mut work, &mut scratch, now) {
        Err(Error::Deadline) => Err(Error::Deadline),
        valid => Ok(valid.unwrap_or(false)),
    }
}

/// What became of a folder.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Step {
    Done,
    /// Something else changed first, so look again.
    Again,
    /// The folder it lies in is not here.
    Lost,
}

impl Run<'_> {
    /// Make the folders here what those there are. One that has not changed
    /// there since it was copied is left as it is.
    pub(super) fn folders(&self, source: &mut Source<impl Remote>) -> Result<(), Halt> {
        let budget = self.copy.store.budget;
        let mut room = Room::new(budget)?;
        let folders = loop {
            match source.folders(&mut room) {
                Err(Other::Away) => source.wait()?,
                folders => break folders?,
            }
        };
        let mut list = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        for folder in folders {
            list.try_push(folder?).map_err(|_| Error::Capacity)?;
        }
        let order = order(budget, &list)?;
        let mut ids = BudgetVec::new(budget).map_err(|_| Error::Capacity)?;
        let mut there = There::new(budget).map_err(|_| Error::Capacity)?;
        for one in &list {
            ids.try_push(one.id).map_err(|_| Error::Capacity)?;
            there.try_insert(one.id, ()).map_err(|_| Error::Capacity)?;
        }
        let mut pause = PAUSE;
        while !self.arrange(&list, &ids, &there, &order)? {
            self.rest(&mut pause)?;
        }
        Ok(())
    }

    /// False says that a folder here went away meanwhile.
    fn arrange(
        &self,
        list: &[Folder<'_>],
        ids: &[&str],
        there: &There<'_>,
        order: &[usize],
    ) -> Result<bool, Halt> {
        let noted = self.patiently(|| {
            self.read(|db, _| {
                let mut noted = self.noted(db, FOLDER, ids)?;
                let here = self.here(db, there)?;
                for one in noted.iter_mut() {
                    // One that was deleted here is made again.
                    *one = one.filter(|noted| here.iter().any(|one| one.id == noted.object));
                }
                Ok(noted)
            })
        })?;
        for at in order {
            let (Some(folder), Some(noted)) = (list.get(*at), noted.get(*at)) else {
                return Err(Error::Corrupt.into());
            };
            let state = folder.state()?;
            if noted.is_some_and(|noted| noted.state == state) {
                continue;
            }
            if !self.patiently(|| allowed(folder.name, self.job()))? {
                return Err(Halt::Folder(Unfit::Name));
            }
            loop {
                match self.patiently(|| self.folder(list, there, folder, &state))?? {
                    Step::Done => break,
                    Step::Again => {}
                    Step::Lost => return Ok(false),
                }
            }
            self.moving()?;
        }
        Ok(true)
    }

    /// Make or change one folder, behind the one it lies in.
    fn folder(
        &self,
        list: &[Folder<'_>],
        ids: &There<'_>,
        folder: &Folder<'_>,
        state: &[u8; 32],
    ) -> Result<Result<Step, Halt>, Error> {
        let Copy { store, .. } = self.copy;
        let job = self.job();
        let mut entropy = SystemEntropy::try_new()?;
        let mut new = [0; 16];
        entropy.fill(&mut new)?;
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let (last, own, parent, here) = self.read_with(&mut db, |db, last| {
            let own = self.one(db, FOLDER, folder.id)?;
            let parent = match folder.parent {
                Some(parent) => self.one(db, FOLDER, parent)?,
                None => None,
            };
            Ok((last, own, parent, self.here(db, ids)?))
        })?;
        let object = |noted: Option<Noted>| noted.map(|noted| noted.object);
        let parent = object(parent);
        let is = |id: Id| here.iter().any(|one| one.id == id);
        if folder.parent.is_some() && !parent.is_some_and(is) {
            return Ok(Ok(Step::Lost));
        }
        let there = |role: &str| list.iter().any(|one| one.role == Some(role));
        let what = (folder.name, parent, folder.role);
        let place = match place(&here, object(own), what, there, store.schema.folders) {
            Ok(place) => place,
            Err(unfit) => return Ok(Err(Halt::Folder(unfit))),
        };
        let mut calls = Calls::new(store.budget, None)?;
        // The two are never one folder's at once, and a Txn takes one folder.
        let bared = here.iter().find(|one| Some(one.id) == place.bared);
        let id = place.id.as_ref().unwrap_or(&new);
        if let Some(bared) = bared {
            let values = [
                Value::Bytes(&bared.id),
                Value::Bool(false),
                Value::Text(&bared.name),
                bared
                    .parent
                    .as_ref()
                    .map_or(Value::Null, |id| Value::Bytes(id)),
                Value::Null,
                Value::Uint(bared.order),
                Value::Bool(bared.subscribed),
            ];
            calls.add("copy_mailbox", &values)?;
        } else {
            let values = [
                Value::Bytes(id),
                Value::Bool(place.id.is_none()),
                Value::Text(folder.name),
                parent.as_ref().map_or(Value::Null, |id| Value::Bytes(id)),
                place.role.map_or(Value::Null, Value::Text),
                Value::Uint(folder.order.into()),
                Value::Bool(folder.subscribed),
            ];
            calls.add("copy_mailbox", &values)?;
            // It was another one there, whose place this one takes.
            let gone = here.iter().find(|one| one.id == *id);
            if let Some(gone) = gone.and_then(|one| one.gone.as_deref()) {
                calls.item(Value::Text(gone))?;
                calls.add("copied_drop", &[Value::Uint(FOLDER)])?;
            }
            note(&mut calls, FOLDER, folder.id, id, state, None)?;
        }
        let done = self.publish(&mut db, last, &calls, job)? && bared.is_none();
        Ok(Ok(if done { Step::Done } else { Step::Again }))
    }

    /// The account's folders.
    fn here(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        there: &There<'_>,
    ) -> Result<BudgetVec<Here>, snapshot::Error> {
        use snapshot::Error::Integrity;
        let Copy { store, account, .. } = self.copy;
        let budget = store.budget;
        let text = |text: &str| BudgetString::copy(budget, text).map_err(|_| CAPACITY);
        let mut all = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
        folders(db, "mailbox_list", account, |row| {
            let (Some(Value::Text(name)), Some(Value::Bool(subscribed))) = (row.get(1), row.get(5))
            else {
                return Err(Integrity);
            };
            let one = Here {
                id: id(row, 0)?,
                name: text(name)?,
                parent: match row.get(2) {
                    Some(Value::Null) => None,
                    _ => Some(id(row, 2)?),
                },
                role: match row.get(3) {
                    Some(Value::Null) => None,
                    Some(Value::Text(role)) => Some(text(role)?),
                    _ => return Err(Integrity),
                },
                order: uint(row, 4)?,
                subscribed,
                copied: false,
                gone: None,
            };
            all.try_push(one).map_err(|_| CAPACITY)
        })?;
        for some in all.chunks_mut(256) {
            let mut objects = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
            for one in some.iter() {
                objects.try_push(one.id).map_err(|_| CAPACITY)?;
            }
            let mut values = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
            for object in &objects {
                values
                    .try_push(Value::Bytes(object))
                    .map_err(|_| CAPACITY)?;
            }
            let args = [
                Arg::Value(Value::Bytes(account.as_bytes())),
                Arg::Value(Value::Uint(FOLDER)),
                Arg::Array(&values),
            ];
            let most = (objects.len(), 1);
            snapshot::known(db, "copied_objects", &args, most, |row| {
                let object = id(row, 0)?;
                let Some(Value::Text(source)) = row.get(1) else {
                    return Err(Integrity);
                };
                for one in some.iter_mut().filter(|one| one.id == object) {
                    if there.contains_key(source) {
                        one.copied = true;
                    } else {
                        one.gone = Some(text(source)?);
                    }
                }
                Ok(())
            })?;
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests;
