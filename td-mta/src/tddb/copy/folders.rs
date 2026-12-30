//! The folders of an account that is copied. Each folder there has one here,
//! which is the same but for what no folder here may have, what another one
//! here has already, and what was changed here since: that stays. What is not
//! the same is said in the report.
//!
//! [`Tree`] is what there is and what is wished, and says the next change
//! that brings the one closer to the other. Each is one Txn, behind which
//! every folder is still in order: none lies in itself, no two in one place
//! have one name, no two have one role, and one is the inbox.
use super::{
    note,
    report::{write, Report},
    Copy, Halt, Home, Noted, Run, CAPACITY, FOLDER, PAUSE,
};
use crate::{
    admission::work::Meter,
    clock::RuntimeClock,
    copying::{folder_state, Error as Other, Folder, Remote, Room, Source},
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
    /// The one at this place in the list, and its state as it was copied.
    There(usize, [u8; 32]),
    /// One that was deleted there, and had this id.
    Gone(BudgetString, [u8; 32]),
}

/// A folder here.
struct Here {
    id: Id,
    name: BudgetString,
    parent: Option<Id>,
    role: Option<BudgetString>,
    order: u32,
    subscribed: bool,
    of: Of,
    /// Whether it was copied and changed here since. Nobody but whoever did
    /// that changes it then.
    edited: bool,
}

impl Here {
    fn is_there(&self) -> bool {
        matches!(self.of, Of::There(..))
    }
    fn has_role(&self, role: Option<&str>) -> bool {
        role.is_some() && self.role.as_deref() == role
    }
    /// What tells how it is here from how it was.
    fn state(&self) -> Result<[u8; 32], Error> {
        let (parent, role) = (self.parent.as_ref(), self.role.as_deref());
        folder_state(&self.name, parent, role, self.order, self.subscribed)
            .map_err(|_| Error::Capacity)
    }
}

/// The next change to one folder.
struct Change {
    /// Which one it is, or none if it is made.
    at: Option<usize>,
    /// How it is afterwards. One that is made has no id before that.
    is: Here,
    /// The one that loses its role to it, and how that is without it.
    bare: Option<(usize, Here)>,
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
    /// What was noted of each in the list when it was copied.
    was: BudgetVec<Option<Noted>>,
    /// Whether something that is still to come belongs in it.
    needed: BudgetVec<bool>,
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
            was: BudgetVec::new(budget).map_err(full)?,
            needed: BudgetVec::new(budget).map_err(full)?,
            most,
        })
    }

    /// Put in a folder that is here, at its place or behind the others.
    fn put(&mut self, at: Option<usize>, mut one: Here) -> Result<(), Error> {
        one.edited = match one.of {
            Of::Own => false,
            Of::There(_, noted) | Of::Gone(_, noted) => one.state()? != noted,
        };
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

    /// The id here of the one at this place in the list, if it was deleted
    /// here.
    fn deleted(&self, at: usize) -> Option<Id> {
        let was = self.was.get(at).copied().flatten()?;
        self.home(at).is_none().then_some(was.object)
    }

    /// The same, if it is not made again.
    fn away(&self, at: usize) -> Option<Id> {
        self.deleted(at)
            .filter(|_| self.needed.get(at) != Some(&true))
    }

    /// Whether the one at this place in the list is new, and lies in one that
    /// is not made again. It would only stand at the top.
    fn is_below(&self, at: usize) -> bool {
        if self.home(at).is_some() || self.needed.get(at) == Some(&true) {
            return false;
        }
        let around = |at: &usize| {
            let parent = self.list.get(*at)?.parent?;
            self.ids.get(parent).copied()
        };
        // None lies in itself.
        std::iter::successors(around(&at), around).any(|at| self.away(at).is_some())
    }

    /// Whether the account can have no other folder.
    fn is_full(&self) -> bool {
        self.here.len() >= self.most
    }

    fn text(&self, text: &str) -> Result<BudgetString, Error> {
        BudgetString::copy(self.budget, text).map_err(full)
    }

    /// What is to change next for the folder at this place in the list. None
    /// if it is as it can be now, or if there is no room for another one.
    fn change(&self, at: usize) -> Result<Option<Change>, Error> {
        let folder = self.list.get(at).ok_or(Error::Corrupt)?;
        if self.away(at).is_some() {
            return Ok(None);
        }
        let above = self.above(at);
        let own = self.home(at).or_else(|| self.vacant(folder, above));
        match own {
            None if self.is_full() || self.is_below(at) => return Ok(None),
            Some(own) if own.edited => {
                let Of::Gone(_, noted) = own.of else {
                    return Ok(None);
                };
                let mut is = self.copy(own)?;
                is.of = Of::There(at, noted);
                let at = self.by.get(&own.id).copied();
                return Ok(Some(Change { at, is, bare: None }));
            }
            _ => {}
        }
        let (role, loser) = self.role(folder.role, own);
        // Until that is another one, it would lie in itself.
        let above = above.filter(|above| !own.is_some_and(|own| self.is_in(*above, own.id)));
        let role = role.map(|role| self.text(role)).transpose()?;
        let mut is = Here {
            id: own.map_or([0; 16], |own| own.id),
            name: self.name(at, own, above)?,
            parent: above,
            role,
            order: folder.order,
            subscribed: folder.subscribed,
            of: Of::Own,
            edited: false,
        };
        let state = is.state()?;
        if own.is_some_and(|own| matches!(own.of, Of::There(_, noted) if noted == state)) {
            return Ok(None);
        }
        is.of = Of::There(at, state);
        let bare = match loser {
            None => None,
            Some(loser) => {
                let mut bare = self.copy(loser)?;
                bare.role = None;
                let state = bare.state()?;
                if let Of::There(_, noted) | Of::Gone(_, noted) = &mut bare.of {
                    *noted = state;
                }
                let at = self.by.get(&loser.id).copied();
                Some((at.ok_or(Error::Corrupt)?, bare))
            }
        };
        let at = own.and_then(|own| self.by.get(&own.id)).copied();
        Ok(Some(Change { at, is, bare }))
    }

    /// A folder here for one there that has none: the one with its role, or
    /// one that was deleted there, if this one was made anew in its place.
    fn vacant(&self, folder: &Folder<'_>, above: Option<Id>) -> Option<&Here> {
        let wished = |role: &str| self.list.iter().any(|one| one.role == Some(role));
        let is_new = |one: &&Here| {
            let gone = matches!(one.of, Of::Gone(..));
            gone && one.parent == above
                && &*one.name == folder.name
                // Else it is that of another folder there.
                && !one.role.as_deref().is_some_and(wished)
        };
        let has_role = |one: &&Here| !one.is_there() && one.has_role(folder.role);
        let by_role = self.here.iter().find(has_role);
        by_role.or_else(|| self.here.iter().find(is_new))
    }

    /// The role that a folder gets that is `own` here, and the folder that
    /// loses it. What was made or changed here loses none, and the inbox is
    /// that until another folder takes it: no account is ever without one.
    fn role<'r>(
        &'r self,
        wished: Option<&'r str>,
        own: Option<&'r Here>,
    ) -> (Option<&'r str>, Option<&'r Here>) {
        let kept = own.and_then(|own| own.role.as_deref());
        if wished == kept || kept == Some("inbox") {
            return (kept, None);
        }
        match self.here.iter().find(|one| one.has_role(wished)) {
            None => (wished, None),
            Some(one) if one.edited || matches!(one.of, Of::Own) => (kept, None),
            loser => (wished, loser),
        }
    }

    fn copy(&self, one: &Here) -> Result<Here, Error> {
        Ok(Here {
            id: one.id,
            name: self.text(&one.name)?,
            parent: one.parent,
            role: one
                .role
                .as_deref()
                .map(|role| self.text(role))
                .transpose()?,
            order: one.order,
            subscribed: one.subscribed,
            of: match &one.of {
                Of::Own => Of::Own,
                Of::There(at, state) => Of::There(*at, *state),
                Of::Gone(id, state) => Of::Gone(self.text(id)?, *state),
            },
            edited: one.edited,
        })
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
            // One that was changed here has the name it has.
            let gets = |at| !self.home(at).is_some_and(|one| one.edited);
            all.filter(move |(other, _)| {
                *other != at && self.above(*other) == above && gets(*other)
            })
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
        if self.away(at).is_some() {
            // The owner wanted that.
            report.line(format_args!(
                "the folder {name:?} was deleted here, and stays away: \
                 no message that is still to come belongs in it"
            ));
            return false;
        }
        if self.is_below(at) {
            report.line(format_args!(
                "the folder {name:?} is not made: it lies in one that was deleted here, and no \
                 message that is still to come belongs in it"
            ));
            return false;
        }
        let Some(here) = self.home(at) else {
            let why = if self.is_full() {
                "the account has as many folders as it may have"
            } else {
                "there was no memory for it"
            };
            report.line(format_args!("the folder {name:?} is not here: {why}"));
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
                 another folder has it, or it was taken away here"
            )),
            (Some(there), Some(here)) => say(format_args!(
                "has the role {here:?} here and {there:?} there"
            )),
            (None, Some(role)) => say(format_args!("has the role {role:?} here, and none there")),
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
        if there.less.order || here.order != there.order {
            say(format_args!(
                "has another place in the order here: \
                 its own was not understood, or it was moved here"
            ));
        }
        if here.subscribed != there.subscribed {
            say(format_args!("is not subscribed to here as it is there"));
        }
        if !same && here.edited {
            report.line(format_args!(
                "the folder {name:?} was changed here since it was copied, and stays so"
            ));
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
    let mut room = Ok(());
    let take = |value: char| {
        if value.len_utf8() > MAX_MAILBOX_NAME - new.len() {
            return false;
        }
        room = new.try_push(value).map_err(full);
        room.is_ok()
    };
    let done = names(end, |meter, work, scratch, now| {
        mailbox_name::composed(&plain, meter, work, scratch, now, take)
    });
    if done == Err(Error::Deadline) {
        return Err(Error::Deadline);
    }
    room?;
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
/// The first time makes all that are missing, and names that move in a ring
/// take three times. Whatever is not as it is there after that is said.
const ROUNDS: usize = 8;

/// What became of a change.
enum Made {
    Done,
    /// There is no memory for it, and the others go on without it.
    Left,
    /// It was not made, or nobody knows, and the tree is what there is now.
    Not,
}

/// Let `make` change the folders in `tree` until nothing is left to change.
fn settle<'t>(
    mut tree: Tree<'t>,
    order: &[usize],
    mut make: impl FnMut(&mut Tree<'t>, &mut Change) -> Result<Made, Halt>,
) -> Result<Tree<'t>, Halt> {
    for _ in 0..ROUNDS {
        let mut calm = true;
        for at in order {
            // Until the store has said yes, this one is not done.
            loop {
                let mut change = match tree.change(*at) {
                    Ok(Some(change)) => change,
                    Ok(None) | Err(Error::Capacity) => break,
                    Err(error) => return Err(error.into()),
                };
                match make(&mut tree, &mut change)? {
                    Made::Done => {
                        if let Some((at, bare)) = change.bare {
                            tree.put(Some(at), bare)?;
                        }
                        tree.put(change.at, change.is)?;
                        calm = false;
                        break;
                    }
                    Made::Left => break,
                    // Those before this one may be other than they were.
                    Made::Not => calm = false,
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
    /// Make the folders here what those there are. One that was changed here
    /// since it was copied is left as it is. What of one cannot be here is
    /// left out or changed. Whatever is not the same is said.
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
        for folder in folders.iter() {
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
        let again = self.again.try_borrow().map_err(|_| Error::Busy)?;
        for (at, one) in said.iter().enumerate() {
            odd += u64::from(tree.compare(at, one, &mut report));
            let home = match (tree.home(at), tree.away(at)) {
                (Some(home), _) => {
                    if again.contains_key(one.id) {
                        report.line(format_args!(
                            "the folder {:?} was deleted here and is made again: \
                             a message that is still to come belongs in it, \
                             or in a folder that it is around",
                            one.name
                        ));
                    }
                    Home::Here(home.id, tree.text(&home.name)?)
                }
                (None, Some(was)) => Home::Away(was),
                (None, None) if tree.is_below(at) => Home::Below,
                (None, None) if tree.is_full() => Home::None,
                (None, None) => Home::Later,
            };
            here.try_insert(tree.text(one.id)?, home).map_err(full)?;
        }
        self.odd.set(odd);
        let mut inbox = tree.here.iter().filter(|one| one.has_role(Some("inbox")));
        self.inbox.set(inbox.next().map(|one| one.id));
        *self.homes.try_borrow_mut().map_err(|_| Error::Busy)? = here;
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
            if self.is_again(tree, change) == Err(Error::Capacity) {
                return Ok(Made::Left);
            }
            match self.make(tree, change, last) {
                Ok(true) => {
                    last += 1;
                    pause = PAUSE;
                    return Ok(Made::Done);
                }
                // Something else changed first.
                Ok(false) => {}
                // It may have been made.
                Err(Error::Busy | Error::Deadline) => self.rest(&mut pause)?,
                Err(Error::Capacity) => return Ok(Made::Left),
                Err(error) => return Err(error.into()),
            }
            (*tree, last) = read()?;
            Ok(Made::Not)
        })
    }

    /// Remember a folder that is made again, for the report.
    fn is_again(&self, tree: &Tree<'_>, change: &Change) -> Result<(), Error> {
        let Of::There(at, _) = change.is.of else {
            return Ok(());
        };
        if change.at.is_none() && tree.deleted(at).is_some() {
            let id = tree.text(tree.list.get(at).ok_or(Error::Corrupt)?.id)?;
            let mut again = self.again.try_borrow_mut().map_err(|_| Error::Busy)?;
            again.try_insert(id, ()).map_err(full)?;
        }
        Ok(())
    }

    /// Which folders in the list a message that is still to come belongs in,
    /// or in one below them.
    fn needed(&self, list: &[Folder<'_>], ids: &There<'_>) -> Result<BudgetVec<bool>, Error> {
        let budget = self.copy.store.budget;
        let mut needed = BudgetVec::filled(budget, list.len(), false).map_err(full)?;
        let wanted = self.wanted.try_borrow().map_err(|_| Error::Busy)?;
        for (id, one) in ids.iter() {
            let mut next = wanted.contains_key(*id).then_some(*one);
            while let Some(at) = next {
                match needed.get_mut(at) {
                    Some(is) if !*is => *is = true,
                    _ => break,
                }
                let parent = list.get(at).and_then(|one| one.parent);
                next = parent.and_then(|parent| ids.get(parent)).copied();
            }
        }
        Ok(needed)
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
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        let mut calls = Calls::new(store.budget, None)?;
        let one = &change.is;
        let parent = one.parent.as_ref();
        // It takes its role from the one that has it.
        let values = [
            Value::Uint(0),
            Value::Bytes(&one.id),
            Value::Bool(old.is_none()),
            Value::Text(&one.name),
            parent.map_or(Value::Null, |id| Value::Bytes(id)),
            one.role.as_deref().map_or(Value::Null, Value::Text),
            Value::Uint(one.order.into()),
            Value::Bool(one.subscribed),
        ];
        calls.add("copy_mailbox", &values)?;
        // It was another one there, whose place this one takes.
        if let Some(Of::Gone(gone, _)) = old.map(|old| &old.of) {
            calls.item(Value::Text(gone))?;
            calls.add("copied_drop", &[Value::Uint(FOLDER)])?;
        }
        for one in [change.bare.as_ref().map(|(_, bare)| bare), Some(&change.is)]
            .into_iter()
            .flatten()
        {
            let (source, state) = match &one.of {
                Of::Own => continue,
                Of::There(at, state) => (tree.list.get(*at).ok_or(Error::Corrupt)?.id, state),
                Of::Gone(source, state) => (&**source, state),
            };
            note(&mut calls, FOLDER, source, &one.id, state, None)?;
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
                order: u32::try_from(uint(row, 4)?).map_err(|_| Integrity)?,
                subscribed,
                of: Of::Own,
                edited: false,
            };
            all.try_push(one).map_err(|_| CAPACITY)
        })?;
        let mut sources = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
        for one in list {
            sources.try_push(one.id).map_err(|_| CAPACITY)?;
        }
        let copied = self.noted(db, FOLDER, &sources)?;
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
                            let noted = copied.get(*at).copied().flatten();
                            Of::There(*at, noted.ok_or(Integrity)?.state)
                        }
                        None => Of::Gone(text(source)?, [0; 32]),
                    };
                }
                Ok(())
            })?;
        }
        let mut gone = BudgetVec::new(budget).map_err(|_| CAPACITY)?;
        for one in &all {
            if let Of::Gone(source, _) = &one.of {
                gone.try_push(&**source).map_err(|_| CAPACITY)?;
            }
        }
        let noted = self.noted(db, FOLDER, &gone)?;
        let gone = all.iter_mut().filter_map(|one| match &mut one.of {
            Of::Gone(_, state) => Some(state),
            _ => None,
        });
        for (state, noted) in gone.zip(&noted) {
            *state = noted.ok_or(Integrity)?.state;
        }
        let corrupt = |error| match error {
            Error::Capacity => CAPACITY,
            _ => Integrity,
        };
        let mut tree = Tree::new(budget, (list, ids), store.schema.folders).map_err(corrupt)?;
        for one in all {
            tree.put(None, one).map_err(corrupt)?;
        }
        tree.needed = self.needed(list, ids).map_err(corrupt)?;
        tree.was = copied;
        Ok(tree)
    }
}

#[cfg(test)]
mod tests;
