//! Deleting emails for good.
use super::{
    change::{Calls, Id, Plan},
    emails::{memberships, of, with_capacity, Ids, Pair, FILED},
    service::{capacity, id, sequence_within, uint},
    RoleSocket,
};
use crate::{
    email_mutation::UpdateResult,
    ids::{AccountId, EmailId},
    ports::Error,
};
use td_alloc::{Budget, BudgetVec};
use td_db_types::Value;
use td_mta_schema::{
    fit::{
        destroys_wide, DestroyBatch, DESTROY_CALL_EMAILS, RETIRE_CALL_BLOBS, SETTLE_CALL_THREADS,
        TXN_ROW_WRITES,
    },
    snapshot,
    write::Writer,
};

/// The most emails one query for their keywords takes.
const WORDED: usize = 3;
/// The most keywords email_destroy_wide deletes.
const KEYWORDS: u64 = 1024;

struct Item {
    email: Id,
    thread: Id,
    blob: Id,
    recipients: u64,
    /// The anchor of its Message-ID was read. It has no other.
    anchored: bool,
    /// One call deletes this email alone.
    wide: bool,
}

/// The emails that go, and what goes or changes with them.
pub(super) struct Deletions {
    pub results: Vec<UpdateResult>,
    items: Vec<Item>,
    /// Each of these in order and once.
    folders: BudgetVec<Id>,
    threads: Vec<Id>,
    blobs: Vec<Id>,
    counts: DestroyBatch,
}

impl Deletions {
    pub fn plan(
        budget: &Budget,
        db: &mut Writer<'_, RoleSocket>,
        account: AccountId,
        last: u64,
        emails: &[EmailId],
    ) -> Result<Self, snapshot::Error> {
        let count = emails.len();
        let mut items = with_capacity(budget, count)?;
        let ids = Ids::new(budget, count, emails.iter().map(|email| email.as_bytes()))?;
        ids.query(db, "destroy_rows", account, (1, 1), |row| {
            for column in [1, 3, 5] {
                sequence_within(row, column, last)?;
            }
            items.push(Item {
                email: id(row, 0)?,
                blob: id(row, 2)?,
                thread: id(row, 4)?,
                recipients: match row.get(6) {
                    Some(Value::Null) => 0,
                    _ => uint(row, 6)?,
                },
                anchored: false,
                wide: false,
            });
            Ok(())
        })?;
        items.sort_unstable_by_key(|item: &Item| item.email);
        let mut results = with_capacity(budget, count)?;
        results.extend(emails.iter().map(|email| {
            match items.binary_search_by_key(email.as_bytes(), |item| item.email) {
                Ok(_) => UpdateResult::Destroyed,
                Err(_) => UpdateResult::NotFound,
            }
        }));
        let mut anchors = 0;
        ids.query(db, "email_anchors", account, (1, 2), |row| {
            sequence_within(row, 1, last)?;
            let email = id(row, 0)?;
            let at = items.binary_search_by_key(&email, |item| item.email);
            let item = at.ok().and_then(|at| items.get_mut(at));
            let item = item.ok_or(snapshot::Error::Integrity)?;
            if std::mem::replace(&mut item.anchored, true) {
                return Err(snapshot::Error::Integrity);
            }
            anchors += 1;
            Ok(())
        })?;
        let recipients = items
            .iter()
            .try_fold(0u64, |sum, item| sum.checked_add(item.recipients))
            .ok_or(snapshot::Error::Integrity)?;
        let mut plan = Self {
            results,
            folders: BudgetVec::new(budget).map_err(capacity)?,
            threads: distinct(budget, &items, |item| item.thread)?,
            blobs: distinct(budget, &items, |item| item.blob)?,
            counts: DestroyBatch {
                emails: items.len() as u64,
                anchors,
                recipients,
                ..DestroyBatch::default()
            },
            items,
        };
        plan.weigh(budget, db, account, last)?;
        plan.counts.mailboxes = plan.folders.len() as u64;
        plan.counts.threads = plan.threads.len() as u64;
        plan.counts.blobs = plan.blobs.len() as u64;
        Ok(plan)
    }

    /// Count the folders and keywords of every email.
    fn weigh(
        &mut self,
        budget: &Budget,
        db: &mut Writer<'_, RoleSocket>,
        account: AccountId,
        last: u64,
    ) -> Result<(), snapshot::Error> {
        let counts = &mut self.counts;
        let mut held = BudgetVec::new(budget).map_err(capacity)?;
        // A folder and a conversation with an email in it.
        let mut pairs: BudgetVec<Pair> = BudgetVec::new(budget).map_err(capacity)?;
        for part in self.items.chunks_mut(FILED) {
            let emails = Ids::new(budget, FILED, part.iter().map(|item| &item.email))?;
            memberships(db, account, last, &emails, &mut held)?;
            for item in part {
                let own = of(&held, &item.email)?;
                for (_, folder) in own {
                    pairs.try_push((*folder, item.thread)).map_err(capacity)?;
                }
                counts.memberships += own.len() as u64;
                item.wide = destroys_wide(own.len() as u64, 0, item.recipients);
            }
            // No transaction writes more, whatever else this one does.
            if counts.memberships > TXN_ROW_WRITES {
                return Err(snapshot::Error::Capacity);
            }
        }
        for part in self.items.chunks_mut(WORDED) {
            let emails = Ids::new(budget, WORDED, part.iter().map(|item| &item.email))?;
            let mut words = [0u64; WORDED];
            // One more than an email may have.
            let each = (1, KEYWORDS as usize + 1);
            emails.query(db, "email_keywords", account, each, |row| {
                sequence_within(row, 2, last)?;
                let email = id(row, 0)?;
                let own = part
                    .iter()
                    .zip(&mut words)
                    .find(|(item, _)| item.email == email);
                *own.ok_or(snapshot::Error::Integrity)?.1 += 1;
                Ok(())
            })?;
            for (item, words) in part.iter_mut().zip(words) {
                if words > KEYWORDS {
                    return Err(snapshot::Error::Capacity);
                }
                counts.keywords += words;
                item.wide |= destroys_wide(0, words, 0);
                counts.wide += u64::from(item.wide);
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        counts.mailbox_threads = pairs.len() as u64;
        for (folder, _) in &pairs {
            if self.folders.last() != Some(folder) {
                self.folders.try_push(*folder).map_err(capacity)?;
            }
        }
        Ok(())
    }
}

fn distinct(
    budget: &Budget,
    items: &[Item],
    of: impl Fn(&Item) -> Id,
) -> Result<Vec<Id>, snapshot::Error> {
    let mut ids = with_capacity(budget, items.len())?;
    ids.extend(items.iter().map(of));
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

impl Plan for Deletions {
    fn calls<'a>(&'a self, budget: &'a Budget) -> Result<Calls<'a>, Error> {
        let mut calls = Calls::new(budget)?;
        if self.items.is_empty() {
            return Ok(calls);
        }
        if !self.counts.fits() {
            return Err(Error::Capacity);
        }
        // Each call goes on numbering the changes where the last one ended.
        let mut first = 0u64;
        for item in self.items.iter().filter(|item| item.wide) {
            let values = [
                Some(Value::Uint(first)),
                Some(Value::Bytes(&item.email)),
                None,
            ];
            calls.add("email_destroy_wide", values)?;
            first += 1;
        }
        let narrow = self.items.iter().filter(|item| !item.wide);
        let narrow = narrow.map(|item| &item.email);
        first = in_parts(
            &mut calls,
            "email_destroy",
            first,
            DESTROY_CALL_EMAILS,
            narrow,
        )?;
        let folders = self.folders.iter();
        first = in_parts(&mut calls, "mailboxes_touch", first, u64::MAX, folders)?;
        let threads = self.threads.iter();
        in_parts(
            &mut calls,
            "threads_settle",
            first,
            SETTLE_CALL_THREADS,
            threads,
        )?;
        for blobs in self.blobs.chunks(RETIRE_CALL_BLOBS as usize) {
            for blob in blobs {
                calls.id(blob)?;
            }
            calls.add_ids("blobs_retire", None)?;
        }
        Ok(calls)
    }
}

/// As many calls as `ids` need with `most` each, and the number of the
/// change after theirs.
fn in_parts<'a>(
    calls: &mut Calls<'a>,
    name: &'static str,
    mut first: u64,
    most: u64,
    ids: impl Iterator<Item = &'a Id>,
) -> Result<u64, Error> {
    let mut count = 0;
    for id in ids {
        if count == most {
            calls.add_ids(name, Some(Value::Uint(first)))?;
            first += count;
            count = 0;
        }
        calls.id(id)?;
        count += 1;
    }
    calls.add_ids(name, Some(Value::Uint(first)))?;
    Ok(first + count)
}
