//! The folders of an account that is copied: which one here is which one
//! there, and what of them is to change.
use super::{
    note,
    report::{write, Report},
    Copy, Halt, Noted, Run, CAPACITY, FOLDER, PAUSE,
};
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    copying::{Error as Other, Folder, Remote, Room, Source},
    format::row::MAX_MAILBOX_NAME,
    mailbox_name,
    ports::{Clock, Error, Tick},
    tddb::{
        change::{Calls, Id},
        service::{folders, id, uint},
        RoleSocket,
    },
};
use std::{fmt::Arguments, time::Instant};
use td_alloc::{Budget, BudgetMap, BudgetString, BudgetVec};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mime::nfc::{HeaderBudget, Scratch};
use td_mta_schema::{
    snapshot,
    write::{Role, Writer},
};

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

/// Where each folder there is in the list, by its id.
type There<'a> = BudgetMap<&'a str, usize>;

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
/// it was here, and `there` says which roles folders there have. It may stay
/// as it is ([`Step::Kept`]), or not come ([`Step::Full`]).
fn place<'a>(
    here: &'a [Here],
    noted: Option<Id>,
    (name, parent, role): (&str, Option<Id>, Option<&'a str>),
    there: impl Fn(&str) -> bool,
    most: usize,
) -> Result<Place<'a>, Step> {
    let own = |one: &&Here| !one.copied;
    // One with the role of another folder there is that folder's.
    let free = |one: &Here| !one.copied && !one.role.as_deref().is_some_and(&there);
    let named = |one: &&Here| one.parent == parent && &*one.name == name && free(one);
    let found = here.iter().find(|one| Some(one.id) == noted);
    let found = found.or_else(|| here.iter().filter(own).find(|one| one.has_role(role)));
    let found = found.or_else(|| here.iter().find(named));
    let id = found.map(|one| one.id);
    if here.iter().any(|one| Some(one.id) != id && named(&one)) {
        return Err(Step::Kept);
    }
    if id.is_none() && here.len() >= most {
        return Err(Step::Full);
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

/// What of the folders there is not the same here.
struct Odd {
    report: Report,
    /// Which of them it is about.
    which: BudgetVec<bool>,
}

impl Odd {
    fn say(&mut self, at: usize, line: Arguments<'_>) {
        if let Some(odd) = self.which.get_mut(at) {
            *odd = true;
        }
        self.report.line(line);
    }
    fn count(&self) -> u64 {
        self.which.iter().filter(|odd| **odd).count() as u64
    }
}

/// Make of `list` folders that can be here, and say in which order each comes
/// behind the one it lies in. The names are still to be [`named`].
fn order(
    budget: &Budget,
    list: &mut [Folder<'_>],
    ids: &There<'_>,
    odd: &mut Odd,
) -> Result<BudgetVec<usize>, Error> {
    let full = |_| Error::Capacity;
    let mut roles = BudgetMap::new(budget).map_err(full)?;
    for (at, one) in list.iter_mut().enumerate() {
        let name = one.name;
        if let Some(role) = one.less.role {
            odd.say(
                at,
                format_args!(
                    "the folder {name:?} is here without its role {role:?}, \
                     which no folder here may have"
                ),
            );
        }
        if let Some(role) = one.role {
            if roles.try_insert(role, ()).map_err(full)?.is_some() {
                one.role = None;
                odd.say(
                    at,
                    format_args!(
                        "the folder {name:?} is here without its role {role:?}, \
                         which another folder there has too"
                    ),
                );
            }
        }
        if one.less.order {
            odd.say(
                at,
                format_args!(
                    "the folder {name:?} is sorted behind the others here: \
                     its own place was not understood"
                ),
            );
        }
        if one.less.parent || one.parent.is_some_and(|parent| !ids.contains_key(parent)) {
            one.parent = None;
            odd.say(
                at,
                format_args!(
                    "the folder {name:?} is in no other folder here: \
                     the one that it is in was not found there"
                ),
            );
        }
    }
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Mark {
        New,
        /// The folder looked at is in it.
        Around,
        Listed,
    }
    let mut order = BudgetVec::new(budget).map_err(full)?;
    let mut marks = BudgetVec::filled(budget, list.len(), Mark::New).map_err(full)?;
    let mut chain = BudgetVec::new(budget).map_err(full)?;
    for at in 0..list.len() {
        let mut next = Some(at);
        while let Some(at) = next {
            let (Some(mark), Some(one)) = (marks.get_mut(at), list.get(at)) else {
                break;
            };
            match mark {
                Mark::Listed => break,
                Mark::New => {
                    *mark = Mark::Around;
                    chain.try_push(at).map_err(full)?;
                    next = one.parent.and_then(|parent| ids.get(parent).copied());
                }
                Mark::Around => {
                    // It is in itself, so the last one is taken out of it.
                    let last = chain.last().copied().ok_or(Error::Corrupt)?;
                    let last_one = list.get_mut(last).ok_or(Error::Corrupt)?;
                    last_one.parent = None;
                    let name = last_one.name;
                    odd.say(
                        last,
                        format_args!(
                            "the folder {name:?} is in no other folder here: \
                             there it is in one that is in itself"
                        ),
                    );
                    break;
                }
            }
        }
        while let Some(at) = chain.pop() {
            *marks.get_mut(at).ok_or(Error::Corrupt)? = Mark::Listed;
            order.try_push(at).map_err(full)?;
        }
    }
    Ok(order)
}

/// The names that the folders in `list` have here, where they are others
/// than there: one that no folder may have, or that two of them have in one
/// place. They are the same each time as long as the list is.
fn named(
    budget: &Budget,
    list: &[Folder<'_>],
    odd: &mut Odd,
    end: Instant,
) -> Result<BudgetVec<Option<BudgetString>>, Error> {
    let full = |_| Error::Capacity;
    // How many of a name there were.
    let mut taken: BudgetMap<(Option<&str>, BudgetString), u64> =
        BudgetMap::new(budget).map_err(full)?;
    let mut names = BudgetVec::new(budget).map_err(full)?;
    for (at, one) in list.iter().enumerate() {
        let name = if allowed(one.name, end)? {
            BudgetString::copy(budget, one.name).map_err(full)?
        } else {
            repaired(budget, one.name, end)?
        };
        let mut key = (one.parent, name);
        if let Some(count) = taken.get(&key).copied() {
            let (_, name) = &key;
            let mut count = count;
            let next = loop {
                count += 1;
                let mut next = name.try_clone().map_err(full)?;
                next.truncate(MAX_MAILBOX_NAME - 24);
                write(&mut next, format_args!(" ({count})"))?;
                let next = (one.parent, next);
                if !taken.contains_key(&next) {
                    break next;
                }
            };
            taken.try_insert(key, count).map_err(full)?;
            key = next;
        }
        let new = &*key.1;
        let other = if new == one.name {
            None
        } else {
            let name = one.name;
            odd.say(
                at,
                format_args!(
                    "the folder {name:?} is called {new:?} here: its own name \
                     is not allowed, or another folder in the same place has it"
                ),
            );
            Some(key.1.try_clone().map_err(full)?)
        };
        names.try_push(other).map_err(full)?;
        taken.try_insert(key, 1).map_err(full)?;
    }
    Ok(names)
}

/// Whether a folder here may have this name.
fn allowed(name: &str, end: Instant) -> Result<bool, Error> {
    match names(end, |meter, work, scratch, now| {
        mailbox_name::valid(name, meter, work, scratch, now)
    }) {
        Err(Error::Deadline) => Err(Error::Deadline),
        valid => Ok(valid.unwrap_or(false)),
    }
}

/// What is left of a name that no folder here may have.
fn repaired(budget: &Budget, name: &str, end: Instant) -> Result<BudgetString, Error> {
    let full = |_| Error::Capacity;
    let mut plain = BudgetString::new(budget).map_err(full)?;
    for value in name.chars().filter(|value| mailbox_name::plain(*value)) {
        plain.try_push(value).map_err(full)?;
    }
    let mut new = BudgetString::new(budget).map_err(full)?;
    let take = |value: char| {
        let fits = value.len_utf8() <= MAX_MAILBOX_NAME - new.len();
        fits && new.try_push(value).is_ok()
    };
    let done = names(end, |meter, work, scratch, now| {
        mailbox_name::composed(&plain, meter, work, scratch, now, take)
    });
    if done == Err(Error::Deadline) {
        return Err(Error::Deadline);
    }
    if done.is_err() || new.is_empty() {
        return BudgetString::copy(budget, "Folder").map_err(full);
    }
    Ok(new)
}

/// Do `work` on a name.
fn names<V>(
    end: Instant,
    work: impl FnOnce(
        &mut Meter,
        &mut HeaderBudget,
        &mut Scratch,
        &mut dyn FnMut() -> Result<Tick, Error>,
    ) -> Result<V, Error>,
) -> Result<V, Error> {
    let clock = RuntimeClock::new();
    let deadline = clock.deadline_before(end)?;
    let mut meter = Meter::new(deadline, crate::search_index::MESSAGE);
    let mut now = || Ok(clock.sample()?.monotonic);
    work(
        &mut meter,
        &mut HeaderBudget::new(),
        &mut Scratch::new(),
        &mut now,
    )
}

/// What became of a folder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Done,
    /// Something else changed first, so look again.
    Again,
    /// It stays as it was here, as another folder here has its new name or
    /// the one that it lies in now is not here.
    Kept,
    /// It is not here, as the account may not have more.
    Full,
    /// The folder it lies in is not here.
    Lost,
}

impl Run<'_> {
    /// Make the folders here what those there are. One that has not changed
    /// there since it was copied is left as it is. What of one cannot be here
    /// is left out or changed, and said.
    pub(super) fn folders(&self, source: &mut Source<impl Remote>) -> Result<(), Halt> {
        let full = |_| Error::Capacity;
        let budget = self.copy.store.budget;
        let mut room = Room::new(budget)?;
        let folders = loop {
            match source.folders(&mut room) {
                Err(Other::Away | Other::Fails) => source.wait()?,
                folders => break folders?,
            }
        };
        let mut report = Report::new(budget).map_err(full)?;
        let mut all = BudgetVec::new(budget).map_err(full)?;
        for folder in folders {
            all.try_push(folder).map_err(full)?;
        }
        // So that two runs do the same whatever order it says them in.
        all.sort_unstable_by_key(|one: &Folder<'_>| (one.id, one.name));
        let names;
        let mut list: BudgetVec<Folder<'_>> = BudgetVec::new(budget).map_err(full)?;
        let mut missing = 0;
        for one in &all {
            let (id, name) = (one.id, one.name);
            if !id.is_empty() && list.last().is_none_or(|last| last.id != id) {
                list.try_push(*one).map_err(full)?;
                continue;
            }
            missing += 1;
            report.line(format_args!(
                "the folder {name:?} is not here: its id {id:?} there is not one of its own"
            ));
        }
        let mut ids = BudgetVec::new(budget).map_err(full)?;
        let mut there = There::new(budget).map_err(full)?;
        for (at, one) in list.iter().enumerate() {
            ids.try_push(one.id).map_err(full)?;
            there.try_insert(one.id, at).map_err(full)?;
        }
        let which = BudgetVec::filled(budget, list.len(), false).map_err(full)?;
        let mut odd = Odd { report, which };
        let order = order(budget, &mut list, &there, &mut odd)?;
        names = named(budget, &list, &mut odd, self.job())?;
        for (one, name) in list.iter_mut().zip(&names) {
            one.name = name.as_deref().unwrap_or(one.name);
        }
        let mut pause = PAUSE;
        let steps = loop {
            if let Some(steps) = self.arrange(&list, &ids, &there, &order)? {
                break steps;
            }
            self.rest(&mut pause)?;
        };
        let mut here = BudgetMap::new(budget).map_err(full)?;
        let own = |text| BudgetString::copy(budget, text).map_err(full);
        for (at, (one, step)) in list.iter().zip(&steps).enumerate() {
            let name = one.name;
            match step {
                Step::Kept => odd.say(
                    at,
                    format_args!(
                        "the folder {name:?} is here as it was before: another folder here \
                         has this name, or the one that it is in there is not here"
                    ),
                ),
                Step::Full => {
                    odd.say(
                        at,
                        format_args!(
                            "the folder {name:?} is not here: \
                             the account has as many folders as it may have"
                        ),
                    );
                    continue;
                }
                _ => {}
            }
            here.try_insert(own(one.id)?, own(name)?).map_err(full)?;
        }
        self.odd.set(odd.count() + missing);
        *self.names.try_borrow_mut().map_err(|_| Error::Busy)? = here;
        *self.folders.try_borrow_mut().map_err(|_| Error::Busy)? = odd.report;
        Ok(())
    }

    /// What became of each folder. None says that one here went away
    /// meanwhile.
    fn arrange(
        &self,
        list: &[Folder<'_>],
        ids: &[&str],
        there: &There<'_>,
        order: &[usize],
    ) -> Result<Option<BudgetVec<Step>>, Halt> {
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
        let budget = self.copy.store.budget;
        let steps = BudgetVec::filled(budget, list.len(), Step::Done);
        let mut steps = steps.map_err(|_| Error::Capacity)?;
        for at in order {
            let (Some(folder), Some(noted)) = (list.get(*at), noted.get(*at)) else {
                return Err(Error::Corrupt.into());
            };
            let around = folder.parent.and_then(|parent| there.get(parent));
            let around = around.and_then(|at| steps.get(*at));
            let state = folder.state()?;
            if noted.is_some_and(|noted| noted.state == state) {
                continue;
            }
            let step = if around == Some(&Step::Full) {
                match noted {
                    Some(_) => Step::Kept,
                    None => Step::Full,
                }
            } else {
                loop {
                    match self.patiently(|| self.folder(list, there, folder, &state))? {
                        Step::Again => {}
                        Step::Lost => return Ok(None),
                        step => break step,
                    }
                }
            };
            if let Some(at) = steps.get_mut(*at) {
                *at = step;
            }
            self.moving()?;
        }
        Ok(Some(steps))
    }

    /// Make or change one folder, behind the one it lies in.
    fn folder(
        &self,
        list: &[Folder<'_>],
        ids: &There<'_>,
        folder: &Folder<'_>,
        state: &[u8; 32],
    ) -> Result<Step, Error> {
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
            return Ok(Step::Lost);
        }
        let there = |role: &str| list.iter().any(|one| one.role == Some(role));
        let what = (folder.name, parent, folder.role);
        let place = match place(&here, object(own), what, there, store.schema.folders) {
            Ok(place) => place,
            Err(step) => return Ok(step),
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
        Ok(if done { Step::Done } else { Step::Again })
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
