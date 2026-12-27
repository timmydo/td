//! Making and removing folders.
use super::{
    change::{Calls, Changes, Id, Plan},
    service::{capacity, sequence_within},
};
use crate::{
    admission::work::Meter,
    ids::MailboxId,
    jmap_request::dispatch::MailboxMutator,
    mailbox_mutation::{ResultEntry, MAX_CREATES},
    mailbox_name,
    ports::{Clock, Error},
    storage::mailboxes::MAX_MAILBOXES,
    store_fs::{
        MailboxCreateCompletion, MailboxCreateRequest, MailboxDeleteCompletion,
        MailboxDeleteRequest, MailboxDeleteResult, MailboxResults, UploadError,
    },
};
use td_alloc::Budget;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot::{self, rows, singleton};

/// A folder to make; no name if it asks for one that is not allowed.
struct Entry<'a> {
    name: Option<&'a str>,
    id: Id,
}

struct Creations<'a> {
    entries: &'a [Entry<'a>],
    /// One for each entry.
    results: Vec<ResultEntry>,
}

struct Deletion {
    folder: Id,
    result: MailboxDeleteResult,
}

impl MailboxMutator for Changes<'_> {
    fn create_mailboxes(
        &self,
        request: MailboxCreateRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxCreateCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        if request.names.len() > MAX_CREATES {
            return Err(Error::Capacity.into());
        }
        let budget = self.service.budget;
        let mut entries =
            td_alloc::with_capacity_in(budget, request.names.len()).map_err(|_| Error::Capacity)?;
        let mut scratch = td_mime::nfc::Scratch::new();
        for name in request.names {
            let mut work = td_mime::nfc::HeaderBudget::new();
            let now = || Ok(self.clock.sample()?.monotonic);
            let valid = mailbox_name::valid(name, meter, &mut work, &mut scratch, now)?;
            entries.push(Entry {
                name: valid.then_some(name),
                id: self.random()?,
            });
        }
        let done = self.apply(request.expected, |db, last| {
            let mut results =
                td_alloc::with_capacity_in(budget, entries.len()).map_err(capacity)?;
            results.extend(entries.iter().map(|entry| match entry.name {
                Some(_) => ResultEntry::Created(MailboxId::from_bytes(entry.id)),
                None => ResultEntry::InvalidName,
            }));
            let mut count = 0usize;
            let args = [Arg::Value(Value::Bytes(self.account.as_bytes()))];
            rows(db, "mailbox_list", &args, |row| {
                sequence_within(row, 6, last)?;
                count += 1;
                if !matches!(row.get(2), Some(Value::Null)) {
                    return Ok(());
                }
                for (entry, result) in entries.iter().zip(&mut results) {
                    if entry
                        .name
                        .is_some_and(|name| row.get(1) == Some(Value::Text(name)))
                    {
                        *result = ResultEntry::AlreadyExists;
                    }
                }
                Ok(())
            })?;
            for (index, entry) in entries.iter().enumerate() {
                let mut before = entries.iter().take(index);
                let twice = before.any(|other| other.name == entry.name);
                match results.get_mut(index) {
                    Some(result @ ResultEntry::Created(_)) if twice => {
                        *result = ResultEntry::AlreadyExists;
                    }
                    Some(ResultEntry::Created(_)) => count += 1,
                    _ => {}
                }
            }
            if count > MAX_MAILBOXES {
                for result in &mut results {
                    if matches!(result, ResultEntry::Created(_)) {
                        *result = ResultEntry::OverQuota;
                    }
                }
            }
            Ok(Creations {
                entries: &entries,
                results,
            })
        })?;
        Ok(MailboxCreateCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            results: MailboxResults::creations(&done.plan.results)?,
            admission_stopped: false,
        })
    }

    fn delete_mailbox(
        &self,
        request: MailboxDeleteRequest,
        _: &mut Meter,
    ) -> Result<MailboxDeleteCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        let folder = request.mailbox.map(|id| *id.as_bytes());
        let done = self.apply(request.expected, |db, last| {
            // An id this server never gives out names no folder.
            let Some(folder) = folder else {
                return Ok(Deletion {
                    folder: [0; 16],
                    result: MailboxDeleteResult::NotFound,
                });
            };
            let args =
                [Value::Bytes(self.account.as_bytes()), Value::Bytes(&folder)].map(Arg::Value);
            let state = singleton(db, "mailbox_destroy_state", &args, |row| {
                sequence_within(row, 1, last)?;
                let is = |column| match row.get(column) {
                    Some(Value::Bool(value)) => Ok(value),
                    _ => Err(snapshot::Error::Integrity),
                };
                Ok(match row.get(0) {
                    Some(Value::Text(_)) => MailboxDeleteResult::Forbidden,
                    _ if is(2)? => MailboxDeleteResult::HasChild,
                    _ if is(3)? => MailboxDeleteResult::HasEmail,
                    _ => MailboxDeleteResult::Destroyed,
                })
            })?;
            Ok(Deletion {
                folder,
                result: state.unwrap_or(MailboxDeleteResult::NotFound),
            })
        })?;
        Ok(MailboxDeleteCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            result: Some(done.plan.result),
            admission_stopped: false,
        })
    }
}

impl Plan for Creations<'_> {
    fn calls<'a>(&'a self, budget: &'a Budget) -> Result<Calls<'a>, Error> {
        let mut calls = Calls::new(budget)?;
        let made = self.entries.iter().zip(&self.results);
        let made = made.filter(|(_, result)| matches!(result, ResultEntry::Created(_)));
        for (ordinal, (entry, _)) in (0u64..).zip(made) {
            let values = [
                Some(Value::Uint(ordinal)),
                Some(Value::Bytes(&entry.id)),
                entry.name.map(Value::Text),
            ];
            calls.add("mailbox_create", values)?;
        }
        Ok(calls)
    }
}

impl Plan for Deletion {
    fn calls<'a>(&'a self, budget: &'a Budget) -> Result<Calls<'a>, Error> {
        let mut calls = Calls::new(budget)?;
        if self.result == MailboxDeleteResult::Destroyed {
            let folder = Some(Value::Bytes(&self.folder));
            calls.add("mailbox_destroy", [folder, None, None])?;
        }
        Ok(calls)
    }
}
