//! Bringing a message that is here to what it is there. The receipt says how
//! the copy left it: as long as it is still so, nobody changed it here, and
//! its folders and flags follow those there. A change that is too long for
//! one Txn takes several, and each leaves a receipt of what is here by then.
use super::{note, Noted, Run, CAPACITY, EMAIL, TOGETHER};
use crate::{
    copying::{message_state, Message},
    ports::Error,
    tddb::{
        change::{Calls, Id},
        destroy::in_parts,
        emails::{memberships, Ids},
        service::{folders, id, sequence_within},
        RoleSocket,
    },
};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_crypto::SystemEntropy;
use td_db_types::Value;
use td_mta_schema::{
    fit::TOUCH_CALL_MAILBOXES,
    snapshot,
    write::{Role, Writer},
};

/// The most folders and flags that a message has here: whoever reads one
/// takes no more.
pub(super) const FOLDERS: usize = 256;
pub(super) const FLAGS: usize = 1024;

/// What is here of a message that was copied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Here {
    /// It, as it is there.
    As,
    /// It, and somebody changed it here since.
    Edited,
    /// It, and there was no memory to see how it is.
    Unsure,
    /// It, and its folders here changed whenever it was to go there.
    Busy,
    /// Nothing: it was deleted here.
    Deleted,
}

/// The folders and flags of a message, in order.
struct Held {
    folders: BudgetVec<Id>,
    flags: BudgetVec<BudgetString>,
}

/// How a message is to be. What is not said stays as it is.
pub(super) struct Wish<'a, 'm> {
    /// Its folders here, in order.
    pub folders: Option<&'a [Id]>,
    /// Whether it stays in the others that it has.
    pub keeps: bool,
    /// The message there with its flags.
    pub flags: Option<&'m Message<'a>>,
}

/// One thing that is another way there.
#[derive(Clone, Copy)]
enum Step<'a> {
    Enter(&'a Id),
    Leave(&'a Id),
    Mark(&'a str),
    Unmark(&'a str),
}

fn full(_: td_alloc::BudgetError) -> Error {
    Error::Capacity
}

fn state<'a>(folders: &[Id], flags: impl Iterator<Item = &'a str>) -> Result<[u8; 32], Error> {
    message_state(folders, flags).map_err(|_| Error::Capacity)
}

impl Held {
    fn has(&self, flag: &str) -> bool {
        let found = self.flags.binary_search_by(|held| (**held).cmp(flag));
        found.is_ok()
    }

    /// What is to be done, in this order, so that it is as `wish` says, at
    /// most [`TOGETHER`] steps of it. Wherever that ends, the message is in a
    /// folder, and in no more than it may be.
    fn steps<'a>(
        &'a self,
        budget: &Budget,
        wish: &Wish<'a, '_>,
    ) -> Result<BudgetVec<Step<'a>>, Error> {
        let folders = wish.folders.unwrap_or(&self.folders);
        let mut flags = BudgetVec::new(budget).map_err(full)?;
        match wish.flags {
            Some(there) => {
                for flag in there.keywords().take(FLAGS) {
                    flags.try_push(flag).map_err(full)?;
                }
            }
            None => {
                for flag in &self.flags {
                    flags.try_push(flag).map_err(full)?;
                }
            }
        }
        let new = |id: &&Id| self.folders.binary_search(id).is_err();
        let old = |id: &&Id| folders.binary_search(id).is_err();
        let room = match wish.keeps {
            true => FOLDERS.saturating_sub(self.folders.len()),
            false => FOLDERS,
        };
        let enter = || folders.iter().filter(new).take(room).map(Step::Enter);
        let leave = self.folders.iter().filter(|_| !wish.keeps);
        let leave = leave.filter(old).map(Step::Leave);
        let off = self.flags.iter().map(|flag| &**flag);
        let off = off.filter(|flag| flags.binary_search(flag).is_err());
        let on = flags.iter().copied().filter(|flag| !self.has(flag));
        let all = enter().take(1).chain(leave).chain(enter().skip(1));
        let all = all.chain(off.map(Step::Unmark)).chain(on.map(Step::Mark));
        let mut steps = BudgetVec::new(budget).map_err(full)?;
        for step in all.take(TOGETHER) {
            steps.try_push(step).map_err(full)?;
        }
        Ok(steps)
    }

    /// Its state when these `steps` are done.
    fn after(&self, budget: &Budget, steps: &[Step<'_>]) -> Result<[u8; 32], Error> {
        let mut folders = BudgetVec::new(budget).map_err(full)?;
        let mut flags = BudgetVec::new(budget).map_err(full)?;
        let is = |goes: &dyn Fn(&Step<'_>) -> bool| steps.iter().any(goes);
        for id in &self.folders {
            if !is(&|step| matches!(step, Step::Leave(one) if *one == id)) {
                folders.try_push(*id).map_err(full)?;
            }
        }
        for flag in &self.flags {
            if !is(&|step| matches!(step, Step::Unmark(one) if *one == &**flag)) {
                flags.try_push(&**flag).map_err(full)?;
            }
        }
        for step in steps {
            match step {
                Step::Enter(id) => folders.try_push(**id).map_err(full)?,
                Step::Mark(flag) => flags.try_push(flag).map_err(full)?,
                Step::Leave(_) | Step::Unmark(_) => {}
            }
        }
        folders.sort_unstable();
        flags.sort_unstable();
        state(&folders, flags.iter().copied())
    }
}

impl Run<'_> {
    /// Whether nobody changed a message here since it was copied.
    pub(super) fn is_as_left(&self, noted: &Noted) -> Result<bool, Error> {
        let held = self.read(|db, last| self.held(db, &noted.object, last))?;
        Ok(state(&held.folders, held.flags.iter().map(|flag| &**flag))? == noted.state)
    }

    /// Make a message that was copied and `noted` as `wish` says, unless
    /// somebody changed it here. Its id there is `source`. None says that one
    /// of the folders that it is to have is not here any more.
    pub(super) fn amend(
        &self,
        source: &str,
        noted: Noted,
        wish: &Wish<'_, '_>,
    ) -> Result<Option<Here>, Error> {
        let (email, mut left) = (&noted.object, noted.state);
        let store = self.copy.store;
        let budget = store.budget;
        let job = self.job();
        let mut entropy = SystemEntropy::try_new()?;
        let mut db = store.connect(Role::Copy, job, &mut entropy)?;
        loop {
            let (last, noted, held, are_here) = self.read_with(&mut db, |db, last| {
                let noted = self.one(db, EMAIL, source)?;
                let held = self.held(db, email, last)?;
                let are_here = self.are_here(db, &held, wish)?;
                Ok((last, noted, held, are_here))
            })?;
            // This run may have changed it, and the answer was lost.
            if let Some(noted) = noted {
                left = noted.state;
            }
            if held.folders.is_empty() {
                return Ok(Some(Here::Deleted));
            }
            let steps = held.steps(budget, wish)?;
            // Whoever changed it here may have made it the same.
            if steps.is_empty() {
                return Ok(Some(Here::As));
            }
            if state(&held.folders, held.flags.iter().map(|flag| &**flag))? != left {
                return Ok(Some(Here::Edited));
            }
            if !are_here {
                return Ok(None);
            }
            let after = held.after(budget, &steps)?;
            let mut calls = Calls::new(budget, None)?;
            calls.id(email)?;
            calls.add_ids("emails_touch", None)?;
            // Whether its folders may count it as read now, or as unread.
            let mut counts = false;
            for step in &steps {
                let (name, value) = match step {
                    Step::Leave(folder) => {
                        let values = [Value::Bytes(email), Value::Bytes(*folder)];
                        calls.add("copy_unfile", &values)?;
                        continue;
                    }
                    Step::Enter(folder) => ("memberships_add", Value::Bytes(*folder)),
                    Step::Mark(flag) => ("keywords_add", Value::Text(flag)),
                    Step::Unmark(flag) => ("keywords_remove", Value::Text(flag)),
                };
                counts |= matches!(value, Value::Text("$seen" | "$draft"));
                calls.id(email)?;
                calls.add(name, &[value])?;
            }
            let moved = steps.iter().filter_map(|step| match step {
                Step::Enter(folder) | Step::Leave(folder) => Some(*folder),
                Step::Mark(_) | Step::Unmark(_) => None,
            });
            let leaves = |id: &&Id| {
                let mut steps = steps.iter();
                steps.any(|step| matches!(step, Step::Leave(folder) if folder == id))
            };
            let stays = held.folders.iter().filter(|id| counts && !leaves(id));
            // The change 0 is the message's.
            in_parts(
                &mut calls,
                "mailboxes_touch",
                1,
                TOUCH_CALL_MAILBOXES,
                moved.chain(stays),
            )?;
            note(&mut calls, EMAIL, source, email, &after, None)?;
            if self.publish(&mut db, last, &calls, job)? {
                left = after;
            }
        }
    }

    /// Whether the folders are here that a message is to have and has not.
    fn are_here(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        held: &Held,
        wish: &Wish<'_, '_>,
    ) -> Result<bool, snapshot::Error> {
        let wished = wish.folders.unwrap_or_default().iter();
        let count = wished.filter(|id| held.folders.binary_search(id).is_err());
        let mut left = count.count();
        if left > 0 && !held.folders.is_empty() {
            folders(db, "mailbox_list", self.copy.account, |row| {
                let folder = id(row, 0)?;
                let is_wished = wish.folders.is_some_and(|all| all.contains(&folder));
                let is_new = is_wished && held.folders.binary_search(&folder).is_err();
                left -= usize::from(is_new);
                Ok(())
            })?;
        }
        Ok(left == 0)
    }

    /// The folders and flags of `email` here. It is in none if it is not
    /// here.
    fn held(
        &self,
        db: &mut Writer<'_, RoleSocket>,
        email: &Id,
        last: u64,
    ) -> Result<Held, snapshot::Error> {
        use snapshot::Error::Integrity;
        let (budget, account) = (self.copy.store.budget, self.copy.account);
        let new = |_| CAPACITY;
        let ids = Ids::new(budget, 1, std::iter::once(email))?;
        let mut pairs = BudgetVec::new(budget).map_err(new)?;
        memberships(db, account, last, &ids, &mut pairs)?;
        let mut folders = BudgetVec::new(budget).map_err(new)?;
        for (_, folder) in &pairs {
            folders.try_push(*folder).map_err(new)?;
        }
        let mut flags = BudgetVec::new(budget).map_err(new)?;
        // One more than an email may have.
        ids.query(db, "email_keywords", account, (1, FLAGS + 1), |row| {
            sequence_within(row, 2, last)?;
            let Some(Value::Text(flag)) = row.get(1) else {
                return Err(Integrity);
            };
            if id(row, 0)? != *email {
                return Err(Integrity);
            }
            let flag = BudgetString::copy(budget, flag).map_err(new)?;
            flags.try_push(flag).map_err(new)
        })?;
        if folders.len() > FOLDERS || flags.len() > FLAGS {
            return Err(Integrity);
        }
        flags.sort_unstable();
        Ok(Held { folders, flags })
    }
}
