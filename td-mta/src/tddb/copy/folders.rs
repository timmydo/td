//! The folders of an account that is copied. Each folder there has one here,
//! which is the same but for what no folder here may have or what another one
//! here has already. What is not the same is said in the report.
//!
//! [`Tree`] is what there is and what is wished, and says the next change
//! that brings the one closer to the other. Each is one Txn, behind which
//! every folder is still in order: none lies in itself, no two in one place
//! have one name, and no two have one role.
use super::{
    note,
    report::{write, Report},
    Copy, Halt, Run, CAPACITY, FOLDER, PAUSE,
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
use std::time::Instant;
use td_alloc::{Budget, BudgetMap, BudgetString, BudgetVec};
use td_crypto::{Entropy, SystemEntropy};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mime::nfc::{HeaderBudget, Scratch};
use td_mta_schema::{
    snapshot,
    write::{Role, Writer},
};

fn full(_: td_alloc::BudgetError) -> Error {
    Error::Capacity
}

/// Which folder there a folder here is.
enum Of {
    /// None: it was made here.
    Own,
    /// The one at this place in the list, with what was noted of it.
    There(usize, [u8; 32]),
    /// One that was deleted there, and had this id.
    Gone(BudgetString),
}

/// A folder here.
struct Here {
    id: Id,
    name: BudgetString,
    parent: Option<Id>,
    role: Option<BudgetString>,
    order: u64,
    subscribed: bool,
    of: Of,
}

impl Here {
    fn is_there(&self) -> bool {
        matches!(self.of, Of::There(..))
    }
    fn has_role(&self, role: Option<&str>) -> bool {
        role.is_some() && self.role.as_deref() == role
    }
    /// Whether `other` says the same of it.
    fn same(&self, other: &Self) -> bool {
        let of = |one: &Self| match &one.of {
            Of::There(at, state) => Some((*at, *state)),
            _ => None,
        };
        self.id == other.id
            && self.name == other.name
            && self.parent == other.parent
            && self.role == other.role
            && self.order == other.order
            && self.subscribed == other.subscribed
            && of(self) == of(other)
    }
}

/// The next change to one folder.
struct Change {
    /// Which one it is, or none if it is made.
    at: Option<usize>,
    /// How it is afterwards. One that is made has no id before that.
    is: Here,
    /// Whether it is noted with it which folder there it is.
    notes: bool,
}

/// Where each folder there is in the list, by its id.
type There<'a> = BudgetMap<&'a str, usize>;

/// The folders here, and those that are wished.
struct Tree<'a> {
    budget: &'a Budget,
    list: &'a [Folder<'a>],
    ids: &'a There<'a>,
    here: BudgetVec<Here>,
    /// Where each is in `here`, by its id.
    by: BudgetMap<Id, usize>,
    /// Which one in `here` each in the list is.
    homes: BudgetVec<Option<usize>>,
    /// The most folders an account may have.
    most: usize,
}

impl<'a> Tree<'a> {
    fn new(
        budget: &'a Budget,
        (list, ids): (&'a [Folder<'a>], &'a There<'a>),
        most: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            budget,
            list,
            ids,
            here: BudgetVec::new(budget).map_err(full)?,
            by: BudgetMap::new(budget).map_err(full)?,
            homes: BudgetVec::filled(budget, list.len(), None).map_err(full)?,
            most,
        })
    }

    /// Put in a folder that is here, at its place or behind the others.
    fn put(&mut self, at: Option<usize>, one: Here) -> Result<(), Error> {
        let place = at.unwrap_or(self.here.len());
        if let Of::There(folder, _) = one.of {
            let home = self.homes.get_mut(folder);
            *home.ok_or(Error::Corrupt)? = Some(place);
        }
        match self.here.get_mut(place) {
            Some(old) => *old = one,
            None => {
                self.by.try_insert(one.id, place).map_err(full)?;
                self.here.try_push(one).map_err(full)?;
            }
        }
        Ok(())
    }

    /// The folder here that the one at this place in the list is.
    fn home(&self, at: usize) -> Option<&Here> {
        self.homes
            .get(at)
            .copied()
            .flatten()
            .and_then(|at| self.here.get(at))
    }

    /// The folder here that the one at this place in the list belongs in.
    fn above(&self, at: usize) -> Option<Id> {
        let parent = self.list.get(at)?.parent?;
        self.home(*self.ids.get(parent)?).map(|one| one.id)
    }

    /// Whether `one` is `other` or lies in it.
    fn is_in(&self, one: Id, other: Id) -> bool {
        let mut next = Some(one);
        for _ in 0..=self.here.len() {
            match next {
                None => return false,
                Some(id) if id == other => return true,
                Some(id) => {
                    let place = self.by.get(&id).and_then(|at| self.here.get(*at));
                    next = place.and_then(|one| one.parent);
                }
            }
        }
        true
    }

    /// Whether a folder there gets this role here. The inbox does not, unless
    /// another one there is it.
    fn is_wanted(&self, role: &str) -> bool {
        let wish = |role| self.list.iter().any(|one| one.role == Some(role));
        let no_inbox = !wish("inbox");
        self.list.iter().enumerate().any(|(at, one)| {
            let stays = || no_inbox && self.home(at).is_some_and(|one| one.has_role(Some("inbox")));
            one.role == Some(role) && !stays()
        })
    }

    fn text(&self, text: &str) -> Result<BudgetString, Error> {
        BudgetString::copy(self.budget, text).map_err(full)
    }

    /// What is to change next for the folder at this place in the list. None
    /// if it is as it can be now, or if there is no room for another one.
    fn change(&self, at: usize) -> Result<Option<Change>, Error> {
        let folder = self.list.get(at).ok_or(Error::Corrupt)?;
        let state = folder.state().map_err(|_| Error::Capacity)?;
        let home = self.home(at);
        // What was done to it here since stays, until it changes there.
        if home.is_some_and(|one| matches!(one.of, Of::There(_, noted) if noted == state)) {
            return Ok(None);
        }
        let above = self.above(at);
        let wanted = |role: &str| self.is_wanted(role);
        // One with the role of another folder there is that folder's.
        let spare = |one: &Here| !one.role.as_deref().is_some_and(wanted);
        let find = |is: &dyn Fn(&Here) -> bool| self.here.iter().find(|one| is(one));
        let own = home
            .or_else(|| find(&|one| !one.is_there() && one.has_role(folder.role)))
            // It was deleted there and made anew.
            .or_else(|| {
                find(&|one| {
                    let gone = matches!(one.of, Of::Gone(_));
                    gone && one.parent == above && &*one.name == folder.name && spare(one)
                })
            });
        if own.is_none() && self.here.len() >= self.most {
            return Ok(None);
        }
        // It keeps a role that no folder there has, and that of the inbox
        // whatever it is there: new mail needs one.
        let kept = own.and_then(|one| one.role.as_deref());
        let kept = kept.filter(|role| !wanted(role));
        let inbox = kept.filter(|role| *role == "inbox");
        let role = inbox.or(folder.role).or(kept);
        let is_own = |one: &Here| own.is_some_and(|own| own.id == one.id);
        let other = |one: &&Here| !is_own(one) && one.has_role(role);
        if let Some(other) = self.here.iter().find(other) {
            let bare = Here {
                id: other.id,
                name: self.text(&other.name)?,
                parent: other.parent,
                role: None,
                order: other.order,
                subscribed: other.subscribed,
                of: match &other.of {
                    Of::Own => Of::Own,
                    Of::There(at, state) => Of::There(*at, *state),
                    Of::Gone(id) => Of::Gone(self.text(id)?),
                },
            };
            return Ok(Some(Change {
                at: self.by.get(&other.id).copied(),
                is: bare,
                notes: false,
            }));
        }
        // Until that is another one, it would lie in itself.
        let above = above.filter(|above| !own.is_some_and(|own| self.is_in(*above, own.id)));
        let name = self.name(at, own, above)?;
        let placed = Folder {
            name: &name,
            parent: folder.parent.filter(|_| above.is_some()),
            role,
            ..*folder
        };
        let placed = placed.state().map_err(|_| Error::Capacity)?;
        let role = role.map(|role| self.text(role)).transpose()?;
        let is = Here {
            id: own.map_or([0; 16], |own| own.id),
            name,
            parent: above,
            role,
            order: folder.order.into(),
            subscribed: folder.subscribed,
            of: Of::There(at, placed),
        };
        if own.is_some_and(|own| own.same(&is)) {
            return Ok(None);
        }
        Ok(Some(Change {
            at: own.and_then(|own| self.by.get(&own.id)).copied(),
            is,
            notes: true,
        }))
    }

    /// The name that the folder at this place in the list gets in `above`:
    /// its own, or if that is taken the one that it has here, or its own with
    /// a number.
    fn name(
        &self,
        at: usize,
        own: Option<&Here>,
        above: Option<Id>,
    ) -> Result<BudgetString, Error> {
        let wished = self.list.get(at).ok_or(Error::Corrupt)?.name;
        // The names that others have here, and those that others will get.
        let others = || {
            let is_other =
                |one: &&Here| one.parent == above && !own.is_some_and(|own| own.id == one.id);
            self.here.iter().filter(is_other).map(|one| &*one.name)
        };
        let wishes = || {
            let all = self.list.iter().enumerate();
            all.filter(|(other, _)| *other != at && self.above(*other) == above)
                .map(|(_, one)| one.name)
        };
        if others().all(|name| name != wished) {
            return self.text(wished);
        }
        if let Some(own) = own {
            if others().chain(wishes()).all(|name| name != &*own.name) {
                return self.text(&own.name);
            }
        }
        let mut new = self.text(wished)?;
        new.truncate(MAX_MAILBOX_NAME - 24);
        let number = |name: &str| {
            let number = name.strip_prefix(&*new)?.strip_prefix(" (")?;
            number.strip_suffix(')')?.parse::<u64>().ok()
        };
        let mut taken = BudgetMap::new(self.budget).map_err(full)?;
        for number in others().chain(wishes()).filter_map(number) {
            taken.try_insert(number, ()).map_err(full)?;
        }
        let mut number = 2u64;
        while taken.contains_key(&number) {
            number += 1;
        }
        write(&mut new, format_args!(" ({number})"))?;
        Ok(new)
    }

    /// Say what of the folder at this place in the list is not here as it is
    /// `there`, and whether anything was.
    fn compare(&self, at: usize, there: &Folder<'_>, report: &mut Report) -> bool {
        let name = there.name;
        let Some(here) = self.home(at) else {
            report.line(format_args!(
                "the folder {name:?} is not here: \
                 the account has as many folders as it may have"
            ));
            return true;
        };
        let mut same = true;
        let mut say = |line: std::fmt::Arguments<'_>| {
            same = false;
            report.line(format_args!("the folder {name:?} {line}"));
        };
        if &*here.name != name {
            let new = &*here.name;
            say(format_args!(
                "is called {new:?} here: its own name is not allowed, \
                 another folder in the same place has it, or it was renamed here"
            ));
        }
        match (there.role.or(there.less.role), here.role.as_deref()) {
            (there, here) if there == here => {}
            (Some(role), None) => say(format_args!(
                "is here without its role {role:?}: no folder here may have it, \
                 or another folder has it"
            )),
            (_, Some(role)) => say(format_args!(
                "has the role {role:?} here, which no folder there has"
            )),
            (None, None) => {}
        }
        let outer = there.parent.map(|parent| {
            let at = self.ids.get(parent);
            at.and_then(|at| self.home(*at)).map(|one| one.id)
        });
        let is_in_place = match outer {
            None => here.parent.is_none() && !there.less.parent,
            Some(outer) => here.parent.is_some() && outer == here.parent,
        };
        if !is_in_place {
            if here.parent.is_none() {
                say(format_args!(
                    "is in no other folder here: the one that it is in there \
                     is not here, or lies in itself"
                ));
            } else {
                say(format_args!("is in another folder here than there"));
            }
        }
        if there.less.order || here.order != u64::from(there.order) {
            say(format_args!(
                "has another place in the order here: \
                 its own was not understood, or it was moved here"
            ));
        }
        if here.subscribed != there.subscribed {
            say(format_args!("is not subscribed to here as it is there"));
        }
        !same
    }
}

/// Make of `list` folders that can be here, and say in which order each comes
/// behind the one it lies in.
fn order(
    budget: &Budget,
    list: &mut [Folder<'_>],
    ids: &There<'_>,
) -> Result<BudgetVec<usize>, Error> {
    let mut roles = BudgetMap::new(budget).map_err(full)?;
    for one in list.iter_mut() {
        if let Some(role) = one.role {
            if roles.try_insert(role, ()).map_err(full)?.is_some() {
                one.role = None;
            }
        }
        one.parent = one.parent.filter(|parent| ids.contains_key(parent));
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
                    list.get_mut(last).ok_or(Error::Corrupt)?.parent = None;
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

/// How often all folders are gone through until nothing changes any more.
/// Names that move in a ring take three times. What is left after that, as
/// somebody else changes folders too, is said, and is for the next run.
const ROUNDS: usize = 8;

/// The most changes to one folder at a time: another one loses its role, and
/// it gets that.
const TURNS: usize = 2;

/// What became of a change.
enum Made<'t> {
    Done,
    /// It was not made, or nobody knows, and this is what there is now.
    Not(Tree<'t>),
}

/// Let `make` change the folders in `tree` until nothing is left to change.
fn settle<'t>(
    mut tree: Tree<'t>,
    order: &[usize],
    mut make: impl FnMut(&Tree<'t>, &mut Change) -> Result<Made<'t>, Halt>,
) -> Result<Tree<'t>, Halt> {
    for _ in 0..ROUNDS {
        let mut calm = true;
        for at in order {
            for _ in 0..TURNS {
                let Some(mut change) = tree.change(*at)? else {
                    break;
                };
                calm = false;
                match make(&tree, &mut change)? {
                    Made::Done => tree.put(change.at, change.is)?,
                    Made::Not(new) => tree = new,
                }
            }
        }
        if calm {
            break;
        }
    }
    Ok(tree)
}

impl Run<'_> {
    /// Make the folders here what those there are. One that has not changed
    /// there since it was copied is left as it is. What of one cannot be here
    /// is left out or changed, and said.
    pub(super) fn folders(&self, source: &mut Source<impl Remote>) -> Result<(), Halt> {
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
        let mut said: BudgetVec<Folder<'_>> = BudgetVec::new(budget).map_err(full)?;
        let mut odd = 0;
        for one in &all {
            let (id, name) = (one.id, one.name);
            if !id.is_empty() && said.last().is_none_or(|last| last.id != id) {
                said.try_push(*one).map_err(full)?;
                continue;
            }
            odd += 1;
            report.line(format_args!(
                "the folder {name:?} is not here: its id {id:?} there is not one of its own"
            ));
        }
        let mut ids = There::new(budget).map_err(full)?;
        let mut names = BudgetVec::new(budget).map_err(full)?;
        let end = self.job();
        for (at, one) in said.iter().enumerate() {
            ids.try_insert(one.id, at).map_err(full)?;
            let other = !allowed(one.name, end)?;
            let name = other.then(|| repaired(budget, one.name, end));
            names.try_push(name.transpose()?).map_err(full)?;
        }
        let mut list = BudgetVec::new(budget).map_err(full)?;
        for (one, name) in said.iter().zip(&names) {
            let name = name.as_deref().unwrap_or(one.name);
            list.try_push(Folder { name, ..*one }).map_err(full)?;
        }
        let order = order(budget, &mut list, &ids)?;
        let tree = self.arrange((&list, &ids), &order)?;
        let mut here = BudgetMap::new(budget).map_err(full)?;
        for (at, one) in said.iter().enumerate() {
            odd += u64::from(tree.compare(at, one, &mut report));
            if let Some(home) = tree.home(at) {
                here.try_insert(tree.text(one.id)?, tree.text(&home.name)?)
                    .map_err(full)?;
            }
        }
        self.odd.set(odd);
        *self.names.try_borrow_mut().map_err(|_| Error::Busy)? = here;
        *self.folders.try_borrow_mut().map_err(|_| Error::Busy)? = report;
        Ok(())
    }

    /// Change the folders here until nothing is left to change.
    fn arrange<'t>(
        &self,
        there: (&'t [Folder<'t>], &'t There<'t>),
        order: &[usize],
    ) -> Result<Tree<'t>, Halt>
    where
        Self: 't,
    {
        let read = || self.patiently(|| self.read(|db, last| Ok((self.tree(db, there)?, last))));
        let (tree, mut last) = read()?;
        let mut pause = PAUSE;
        settle(tree, order, |tree, change| {
            self.moving()?;
            match self.make(tree, change, last) {
                Ok(true) => {
                    last += 1;
                    return Ok(Made::Done);
                }
                // Something else changed first.
                Ok(false) => {}
                // It may have been made.
                Err(Error::Busy | Error::Deadline) => self.rest(&mut pause)?,
                Err(error) => return Err(error.into()),
            }
            let tree;
            (tree, last) = read()?;
            Ok(Made::Not(tree))
        })
    }

    /// Make one change, unless there was another one behind `last`.
    fn make(&self, tree: &Tree<'_>, change: &mut Change, last: u64) -> Result<bool, Error> {
        let store = self.copy.store;
        let job = self.job();
        let mut entropy = SystemEntropy::try_new()?;
        let old = change.at.and_then(|at| tree.here.get(at));
        if old.is_none() {
            entropy.fill(&mut change.is.id)?;
        }
        let new = &change.is;
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let mut calls = Calls::new(store.budget, None)?;
        let parent = new.parent.as_ref();
        let values = [
            Value::Bytes(&new.id),
            Value::Bool(old.is_none()),
            Value::Text(&new.name),
            parent.map_or(Value::Null, |id| Value::Bytes(id)),
            new.role.as_deref().map_or(Value::Null, Value::Text),
            Value::Uint(new.order),
            Value::Bool(new.subscribed),
        ];
        calls.add("copy_mailbox", &values)?;
        if let (true, Of::There(at, state)) = (change.notes, &new.of) {
            // It was another one there, whose place this one takes.
            if let Some(Of::Gone(gone)) = old.map(|old| &old.of) {
                calls.item(Value::Text(gone))?;
                calls.add("copied_drop", &[Value::Uint(FOLDER)])?;
            }
            let folder = tree.list.get(*at).ok_or(Error::Corrupt)?;
            note(&mut calls, FOLDER, folder.id, &new.id, state, None)?;
        }
        self.publish(&mut db, last, &calls, job)
    }

    /// The account's folders.
    fn tree<'t>(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        (list, ids): (&'t [Folder<'t>], &'t There<'t>),
    ) -> Result<Tree<'t>, snapshot::Error>
    where
        Self: 't,
    {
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
                of: Of::Own,
            };
            all.try_push(one).map_err(|_| CAPACITY)
        })?;
        let mut sources = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
        for one in list {
            sources.try_push(one.id).map_err(|_| CAPACITY)?;
        }
        let noted = self.noted(db, FOLDER, &sources)?;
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
                    one.of = match ids.get(source) {
                        Some(at) => {
                            let noted = noted.get(*at).copied().flatten();
                            Of::There(*at, noted.ok_or(Integrity)?.state)
                        }
                        None => Of::Gone(text(source)?),
                    };
                }
                Ok(())
            })?;
        }
        let corrupt = |error| match error {
            Error::Capacity => CAPACITY,
            _ => Integrity,
        };
        let mut tree = Tree::new(budget, (list, ids), store.schema.folders).map_err(corrupt)?;
        for one in all {
            tree.put(None, one).map_err(corrupt)?;
        }
        Ok(tree)
    }
}

#[cfg(test)]
mod tests;
