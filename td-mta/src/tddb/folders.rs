//! Making, changing and removing folders.
use super::{
    change::{Calls, Changes, Id, Plan},
    service::{capacity, folders, id, sequence_within, uint},
};
use crate::{
    admission::work::Meter,
    ids::MailboxId,
    jmap_request::dispatch::MailboxMutator,
    mailbox_mutation::{ResultEntry, MAX_CREATES},
    mailbox_name,
    ports::{Clock, Error},
    store_fs::{
        MailboxCreateCompletion, MailboxCreateRequest, MailboxDeleteCompletion,
        MailboxDeleteRequest, MailboxDeleteResult, MailboxEditCompletion, MailboxEditRequest,
        MailboxEditResult, MailboxPlace, MailboxResults, NewMailbox, UploadError,
    },
};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mta_schema::snapshot::{self, singleton};

/// A folder to make.
struct Entry<'a> {
    folder: NewMailbox<'a>,
    id: Id,
    /// Whether its name is allowed.
    valid: bool,
    /// Whether the folder that it goes into is there.
    placed: bool,
    /// Whether another one there has its name.
    taken: bool,
}

struct Creations<'a> {
    entries: BudgetVec<Entry<'a>>,
    /// One for each entry.
    results: BudgetVec<ResultEntry>,
}

struct Deletion {
    folder: Id,
    result: MailboxDeleteResult,
}

/// A folder as it is, or as it is to be.
#[derive(PartialEq)]
struct Folder {
    name: BudgetString,
    parent: Option<Id>,
    order: u32,
    subscribed: bool,
}

struct Alteration {
    id: Id,
    /// How it is to be, if it is another way.
    folder: Option<Folder>,
    result: MailboxEditResult,
}

impl From<MailboxEditResult> for Alteration {
    fn from(result: MailboxEditResult) -> Self {
        Self {
            id: [0; 16],
            folder: None,
            result,
        }
    }
}

/// The folder that this row of mailbox_list lies in.
fn parent(row: Row<'_>) -> Result<Option<Id>, snapshot::Error> {
    match row.get(2) {
        Some(Value::Null) => Ok(None),
        _ => id(row, 2).map(Some),
    }
}

/// The parent that a place names. The outer none is a folder that this server
/// never gave out.
fn named(place: MailboxPlace) -> Option<Option<Id>> {
    match place {
        MailboxPlace::Top => Some(None),
        MailboxPlace::In(id) => Some(Some(*id.as_bytes())),
        MailboxPlace::Nowhere => None,
    }
}

impl Folder {
    fn read(budget: &Budget, row: Row<'_>) -> Result<Self, snapshot::Error> {
        let (Some(Value::Text(name)), Some(Value::Bool(subscribed))) = (row.get(1), row.get(5))
        else {
            return Err(snapshot::Error::Integrity);
        };
        Ok(Self {
            name: BudgetString::copy(budget, name).map_err(capacity)?,
            parent: parent(row)?,
            order: u32::try_from(uint(row, 4)?).map_err(|_| snapshot::Error::Integrity)?,
            subscribed,
        })
    }
}

/// Whether the folder `id` is `outer` or around it, by each folder and its
/// parent in the order of the ids; none if `outer` is not there.
fn encloses(tree: &[(Id, Option<Id>)], id: Id, outer: Id) -> Option<bool> {
    let mut next = Some(outer);
    // Each step is another folder, as none here lies in itself.
    for _ in 0..=tree.len() {
        let Some(at) = next else {
            return Some(false);
        };
        if at == id {
            return Some(true);
        }
        let place = tree.binary_search_by_key(&at, |(id, _)| *id).ok()?;
        next = tree.get(place)?.1;
    }
    Some(true)
}

impl MailboxMutator for Changes<'_> {
    fn create_mailboxes(
        &self,
        request: MailboxCreateRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxCreateCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        if request.folders.len() > MAX_CREATES {
            return Err(Error::Capacity.into());
        }
        let budget = self.service.budget;
        let room = |_| Error::Capacity;
        let mut names =
            td_alloc::BudgetVec::with_capacity(budget, request.folders.len()).map_err(room)?;
        let mut scratch = td_mime::nfc::Scratch::new();
        for folder in request.folders {
            let mut work = td_mime::nfc::HeaderBudget::new();
            let now = || Ok(self.clock.sample()?.monotonic);
            let valid = mailbox_name::valid(folder.name, meter, &mut work, &mut scratch, now)?;
            names.try_push((valid, self.random()?)).map_err(room)?;
        }
        let done = self.apply(request.expected, None, |db, last| {
            let mut entries =
                td_alloc::BudgetVec::with_capacity(budget, names.len()).map_err(capacity)?;
            let mut results =
                td_alloc::BudgetVec::with_capacity(budget, names.len()).map_err(capacity)?;
            for (folder, (valid, id)) in request.folders.iter().zip(names.iter()) {
                let entry = Entry {
                    folder: *folder,
                    id: *id,
                    valid: *valid,
                    placed: folder.place == MailboxPlace::Top,
                    taken: false,
                };
                entries.try_push(entry).map_err(capacity)?;
            }
            let mut count = 0usize;
            folders(db, "mailbox_list", self.account, |row| {
                sequence_within(row, 6, last)?;
                count += 1;
                let (own, parent) = (id(row, 0)?, parent(row)?);
                for entry in entries.iter_mut() {
                    let place = named(entry.folder.place);
                    entry.placed |= place == Some(Some(own));
                    entry.taken |=
                        place == Some(parent) && row.get(1) == Some(Value::Text(entry.folder.name));
                }
                Ok(())
            })?;
            for (index, entry) in entries.iter().enumerate() {
                let same = |other: &&Entry<'_>| {
                    other.folder.name == entry.folder.name
                        && other.folder.place == entry.folder.place
                };
                let twice = entries.iter().take(index).any(|other| same(&other));
                let result = if !entry.valid {
                    ResultEntry::InvalidName
                } else if !entry.placed {
                    ResultEntry::InvalidParent
                } else if entry.taken || twice {
                    ResultEntry::AlreadyExists
                } else {
                    count += 1;
                    ResultEntry::Created(MailboxId::from_bytes(entry.id))
                };
                results.try_push(result).map_err(capacity)?;
            }
            if count > self.service.schema.folders {
                for result in results.iter_mut() {
                    if matches!(result, ResultEntry::Created(_)) {
                        *result = ResultEntry::OverQuota;
                    }
                }
            }
            Ok(Creations { entries, results })
        })?;
        Ok(MailboxCreateCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            results: MailboxResults::creations(&done.plan.results)?,
            admission_stopped: false,
        })
    }

    fn edit_mailbox(
        &self,
        request: MailboxEditRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxEditCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        let budget = self.service.budget;
        let mut valid = true;
        if let Some(name) = request.edit.and_then(|edit| edit.name) {
            let mut work = td_mime::nfc::HeaderBudget::new();
            let now = || Ok(self.clock.sample()?.monotonic);
            let mut scratch = td_mime::nfc::Scratch::new();
            valid = mailbox_name::valid(name, meter, &mut work, &mut scratch, now)?;
        }
        let done = self.apply(request.expected, None, |db, last| {
            let Some(own) = request.mailbox.map(|id| *id.as_bytes()) else {
                return Ok(MailboxEditResult::NotFound.into());
            };
            let mut tree = BudgetVec::new(budget).map_err(capacity)?;
            let mut was = None;
            folders(db, "mailbox_list", self.account, |row| {
                sequence_within(row, 6, last)?;
                let one = id(row, 0)?;
                if one == own {
                    was = Some(Folder::read(budget, row)?);
                }
                tree.try_push((one, parent(row)?)).map_err(capacity)
            })?;
            let Some(was) = was else {
                return Ok(MailboxEditResult::NotFound.into());
            };
            let Some(edit) = request.edit else {
                return Ok(MailboxEditResult::Invalid.into());
            };
            if !valid {
                return Ok(MailboxEditResult::InvalidName.into());
            }
            let name = edit.name.unwrap_or(&was.name);
            let parent_id = match edit.place.map(named) {
                None => was.parent,
                Some(Some(parent)) => parent,
                Some(None) => return Ok(MailboxEditResult::InvalidParent.into()),
            };
            let folder = Folder {
                name: BudgetString::copy(budget, name).map_err(capacity)?,
                parent: parent_id,
                order: edit.order.unwrap_or(was.order),
                subscribed: edit.subscribed.unwrap_or(was.subscribed),
            };
            if folder.parent != was.parent
                && folder
                    .parent
                    .is_some_and(|outer| encloses(&tree, own, outer) != Some(false))
            {
                return Ok(MailboxEditResult::InvalidParent.into());
            }
            if (&*folder.name, folder.parent) != (&*was.name, was.parent) {
                let mut taken = false;
                folders(db, "mailbox_list", self.account, |row| {
                    taken |= row.get(1) == Some(Value::Text(&folder.name))
                        && parent(row)? == folder.parent
                        && id(row, 0)? != own;
                    Ok(())
                })?;
                if taken {
                    return Ok(MailboxEditResult::AlreadyExists.into());
                }
            }
            Ok(Alteration {
                id: own,
                folder: (folder != was).then_some(folder),
                result: MailboxEditResult::Updated,
            })
        })?;
        Ok(MailboxEditCompletion {
            before_epoch: self.service.epoch,
            before_sequence: done.before,
            outcome: done.outcome,
            result: done.plan.result,
        })
    }

    fn delete_mailbox(
        &self,
        request: MailboxDeleteRequest,
        _: &mut Meter,
    ) -> Result<MailboxDeleteCompletion, UploadError> {
        self.allow(request.account, request.device)?;
        let folder = request.mailbox.map(|id| *id.as_bytes());
        let done = self.apply(request.expected, None, |db, last| {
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
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let made = self.entries.iter().zip(self.results.iter());
        let made = made.filter(|(_, result)| matches!(result, ResultEntry::Created(_)));
        for (ordinal, (entry, _)) in (0u64..).zip(made) {
            let folder = &entry.folder;
            let parent = match &folder.place {
                MailboxPlace::In(id) => Value::Bytes(id.as_bytes()),
                _ => Value::Null,
            };
            let values = [
                Value::Uint(ordinal),
                Value::Bytes(&entry.id),
                Value::Text(folder.name),
                parent,
                Value::Uint(folder.order.into()),
                Value::Bool(folder.subscribed),
            ];
            calls.add("mailbox_create", &values)?;
        }
        Ok(())
    }
}

impl Plan for Alteration {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let Some(folder) = &self.folder else {
            return Ok(());
        };
        let parent = folder.parent.as_ref();
        let values = [
            Value::Bytes(&self.id),
            Value::Text(&folder.name),
            parent.map_or(Value::Null, |id| Value::Bytes(id)),
            Value::Uint(folder.order.into()),
            Value::Bool(folder.subscribed),
        ];
        calls.add("mailbox_edit", &values)
    }
}

impl Plan for Deletion {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        if self.result == MailboxDeleteResult::Destroyed {
            calls.add("mailbox_destroy", &[Value::Bytes(&self.folder)])?;
        }
        Ok(())
    }
}
