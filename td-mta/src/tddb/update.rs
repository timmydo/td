//! Marking emails and moving them between folders.
use super::{
    change::{Calls, Changes, Id, Plan},
    destroy::{in_parts, Deletions},
    emails::{memberships, of, with_capacity, Ids, Pair, FILED},
    service::{capacity, id, sequence_within, Service},
    RoleSocket,
};
use crate::{
    admission::work::Meter,
    email_mutation::{Update, UpdateResult, MAX_UPDATES},
    ids::AccountId,
    jmap_request::dispatch::EmailMutator,
    ports::Error,
    store_fs::{
        EmailDestroyCompletion, EmailDestroyRequest, EmailResults, EmailUpdateCompletion,
        EmailUpdateRequest, UploadError,
    },
};
use td_alloc::{Budget, BudgetVec};
use td_db_types::Value;
use td_mta_schema::{
    fit::{FlagBatch, KEYWORD_CALL_MEMBERSHIPS, TOUCH_CALL_MAILBOXES, TXN_ROW_WRITES},
    snapshot,
    write::Writer,
};

const SEEN: &str = "$seen";
const FLAGGED: &str = "$flagged";

/// One email and what becomes of it; nothing is left to do for a value
/// that is `None`.
struct Item {
    email: Id,
    seen: Option<bool>,
    flagged: Option<bool>,
    target: Option<Id>,
    /// The folders it is in afterwards, if its read mark changes.
    held: u64,
}

impl Item {
    fn mark(&self, keyword: &str) -> Option<bool> {
        if keyword == SEEN {
            self.seen
        } else {
            self.flagged
        }
    }
}

/// The emails that change, in the order of their ids, and the folders
/// that do.
struct Updates {
    results: Vec<UpdateResult>,
    items: Vec<Item>,
    /// A folder and an email that leaves or enters it, in that order.
    removed: BudgetVec<Pair>,
    added: BudgetVec<Pair>,
    folders: BudgetVec<Id>,
}

impl EmailMutator for Changes<'_> {
    fn update(
        &self,
        request: EmailUpdateRequest<'_>,
        _: &mut Meter,
    ) -> Result<EmailUpdateCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        let updates = request.updates;
        if updates.len() > MAX_UPDATES {
            return Err(Error::Capacity.into());
        }
        let done = self.apply(request.expected, None, |db, last| {
            Updates::plan(&self.service, db, self.account, last, updates)
        })?;
        Ok(EmailUpdateCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            results: EmailResults::updates(&done.plan.results)?,
            admission_stopped: false,
        })
    }

    fn destroy(
        &self,
        request: EmailDestroyRequest<'_>,
        _: &mut Meter,
    ) -> Result<EmailDestroyCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        let emails = request.emails;
        if emails.len() > MAX_UPDATES {
            return Err(Error::Capacity.into());
        }
        let done = self.apply(request.expected, None, |db, last| {
            Deletions::plan(self.service.budget, db, self.account, last, emails)
        })?;
        Ok(EmailDestroyCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            results: EmailResults::deletions(&done.plan.results)?,
            admission_stopped: false,
        })
    }
}

impl Updates {
    fn plan(
        service: &Service<'_>,
        db: &mut Writer<'_, RoleSocket>,
        account: AccountId,
        last: u64,
        updates: &[Update],
    ) -> Result<Self, snapshot::Error> {
        let budget = service.budget;
        // Which of the emails exist, by id, and whether each is marked read
        // and flagged.
        let mut found = with_capacity(budget, updates.len())?;
        let emails = updates.iter().map(|update| update.email.as_bytes());
        let emails = Ids::new(budget, updates.len(), emails)?;
        emails.query(db, "emails_changed", account, (1, 1), |row| {
            sequence_within(row, 1, last)?;
            found.push((id(row, 0)?, [false; 2]));
            Ok(())
        })?;
        found.sort_unstable();
        emails.query(db, "flag_keywords", account, (2, 1), |row| {
            sequence_within(row, 2, last)?;
            let slot = match row.get(1) {
                Some(Value::Text(SEEN)) => 0,
                Some(Value::Text(FLAGGED)) => 1,
                _ => return Err(snapshot::Error::Integrity),
            };
            let email = id(row, 0)?;
            let at = found.binary_search_by_key(&email, |(id, _)| *id);
            let marks = at.ok().and_then(|at| found.get_mut(at));
            let mark = marks.and_then(|(_, marks)| marks.get_mut(slot));
            *mark.ok_or(snapshot::Error::Integrity)? = true;
            Ok(())
        })?;
        let mut targets = with_capacity(budget, updates.len())?;
        let named = updates.iter().filter_map(|update| update.mailbox.as_ref());
        let named = Ids::new(budget, updates.len(), named.map(|id| id.as_bytes()))?;
        named.query(db, "mailbox_rows", account, (1, 1), |row| {
            sequence_within(row, 6, last)?;
            targets.push(id(row, 0)?);
            Ok(())
        })?;

        let mut plan = Self {
            results: with_capacity(budget, updates.len())?,
            items: with_capacity(budget, updates.len())?,
            removed: BudgetVec::new(budget).map_err(capacity)?,
            added: BudgetVec::new(budget).map_err(capacity)?,
            folders: BudgetVec::new(budget).map_err(capacity)?,
        };
        for update in updates {
            let email = *update.email.as_bytes();
            let target = update.mailbox.map(|mailbox| *mailbox.as_bytes());
            let at = found.binary_search_by_key(&email, |(id, _)| *id);
            let found = at.ok().and_then(|at| found.get(at));
            plan.results.push(match found {
                None => UpdateResult::NotFound,
                Some(_) if target.is_some_and(|target| !targets.contains(&target)) => {
                    UpdateResult::InvalidMailbox
                }
                Some((_, [seen, flagged])) => {
                    plan.items.push(Item {
                        email,
                        seen: update.seen.filter(|value| value != seen),
                        flagged: update.flagged.filter(|value| value != flagged),
                        target,
                        held: 0,
                    });
                    UpdateResult::Updated
                }
            });
        }
        plan.items.sort_unstable_by_key(|item| item.email);
        plan.file(budget, db, account, last)?;
        plan.items
            .retain(|item| item.seen.is_some() || item.flagged.is_some() || item.target.is_some());
        plan.removed.sort_unstable();
        plan.added.sort_unstable();
        plan.folders.sort_unstable();
        plan.folders.dedup();
        Ok(plan)
    }

    /// Find the folders the emails leave and enter, and those that count
    /// one more or one fewer unread.
    fn file(
        &mut self,
        budget: &Budget,
        db: &mut Writer<'_, RoleSocket>,
        account: AccountId,
        last: u64,
    ) -> Result<(), snapshot::Error> {
        let filed = |item: &&mut Item| item.seen.is_some() || item.target.is_some();
        let mut items = self.items.iter_mut().filter(filed);
        let mut held = BudgetVec::new(budget).map_err(capacity)?;
        loop {
            let mut part: [_; FILED] = std::array::from_fn(|_| items.next());
            let emails = part.iter().flatten().map(|item| &item.email);
            let emails = Ids::new(budget, FILED, emails)?;
            if emails.is_empty() {
                return Ok(());
            }
            memberships(db, account, last, &emails, &mut held)?;
            for item in part.iter_mut().flatten() {
                let own = of(&held, &item.email)?;
                let seen = item.seen.is_some();
                let add = |list: &mut BudgetVec<_>, folder: &Id| {
                    list.try_push((*folder, item.email)).map_err(capacity)
                };
                let mut stays = own.len();
                let mut moved = false;
                if let Some(target) = &item.target {
                    let present = own.iter().any(|(_, folder)| folder == target);
                    moved = !present || own.len() > 1;
                    stays = 1;
                    for (_, folder) in own.iter().filter(|(_, folder)| folder != target) {
                        add(&mut self.removed, folder)?;
                    }
                    if !present {
                        add(&mut self.added, target)?;
                        self.folders.try_push(*target).map_err(capacity)?;
                    }
                }
                item.held = if seen { stays as u64 } else { 0 };
                for (_, folder) in own {
                    if seen || item.target.is_some_and(|target| target != *folder) {
                        self.folders.try_push(*folder).map_err(capacity)?;
                    }
                }
                if !moved {
                    item.target = None;
                }
            }
            // No transaction writes more, whatever else this one does.
            if self.folders.len() as u64 > TXN_ROW_WRITES {
                return Err(snapshot::Error::Capacity);
            }
        }
    }
}

impl Plan for Updates {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if self.items.is_empty() {
            return Ok(());
        }
        for item in &self.items {
            calls.id(&item.email)?;
        }
        calls.add_ids("emails_touch", None)?;
        let left = by_folder(calls, "memberships_remove", &self.removed)?;
        let gained = by_folder(calls, "memberships_add", &self.added)?;
        let (mut keyword_rows, mut keyword_calls, mut held) = (0u64, 0u64, 0u64);
        for keyword in [SEEN, FLAGGED] {
            for (name, value) in [("keywords_add", true), ("keywords_remove", false)] {
                let mut full = 0u64;
                for item in self
                    .items
                    .iter()
                    .filter(|item| item.mark(keyword) == Some(value))
                {
                    if keyword == SEEN {
                        full = full.saturating_add(item.held);
                        held = held.saturating_add(item.held);
                        if full > KEYWORD_CALL_MEMBERSHIPS {
                            calls.add_ids(name, Some(Value::Text(keyword)))?;
                            keyword_calls += 1;
                            full = item.held;
                        }
                    }
                    calls.id(&item.email)?;
                    keyword_rows += 1;
                }
                keyword_calls += u64::from(calls.add_ids(name, Some(Value::Text(keyword)))?);
            }
        }
        let batch = FlagBatch {
            changed: self.items.len() as u64,
            keyword_rows,
            seen_memberships: held,
            removed: self.removed.len() as u64,
            added: self.added.len() as u64,
            mailboxes: self.folders.len() as u64,
            keyword_calls,
            mailboxes_left: left,
            mailboxes_gained: gained,
        };
        if !batch.fits() {
            return Err(Error::Capacity);
        }
        let folders = self.folders.iter();
        in_parts(
            calls,
            "mailboxes_touch",
            batch.changed,
            TOUCH_CALL_MAILBOXES,
            folders,
        )?;
        Ok(())
    }
}

/// One call a folder, for `pairs` of a folder and an email in order.
fn by_folder<'a>(
    calls: &mut Calls<'a>,
    name: &'static str,
    pairs: &'a [Pair],
) -> Result<u64, Error> {
    let mut count = 0;
    for pairs in pairs.chunk_by(|(one, _), (other, _)| one == other) {
        for (_, email) in pairs {
            calls.id(email)?;
        }
        let folder = pairs.first().map(|(folder, _)| Value::Bytes(folder));
        calls.add_ids(name, folder)?;
        count += 1;
    }
    Ok(count)
}
