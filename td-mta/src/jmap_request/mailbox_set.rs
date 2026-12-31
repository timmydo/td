//! Folder creation, and the change or deletion of one folder a call, for
//! td-mail; output is prepaid.
use super::{
    email_set::failure,
    push::{Children, Item, Name},
    Error, Worker,
};
use crate::{
    admission::work::Meter,
    bounded::TextBuffer,
    store_fs::{
        MailboxCreateCompletion, MailboxCreateRequest, MailboxCreateResult,
        MailboxDeleteCompletion, MailboxDeleteRequest, MailboxDeleteResult, MailboxEdit,
        MailboxEditCompletion, MailboxEditRequest, MailboxEditResult, MailboxPlace, MutationOutput,
        NewMailbox, UploadError, MAX_MAILBOX_CREATES,
    },
    sync::{DataState, DataType},
    wire,
};
use std::ops::Range;
use td_json::{arena, scan};

pub trait MailboxMutator {
    fn create_mailboxes(
        &self,
        request: MailboxCreateRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxCreateCompletion, UploadError>;
    fn edit_mailbox(
        &self,
        request: MailboxEditRequest<'_>,
        meter: &mut Meter,
    ) -> Result<MailboxEditCompletion, UploadError>;
    fn delete_mailbox(
        &self,
        request: MailboxDeleteRequest,
        meter: &mut Meter,
    ) -> Result<MailboxDeleteCompletion, UploadError>;
}

struct Creation {
    key: Name,
    /// None if what was asked for may not be.
    folder: Option<Properties>,
    slot: usize,
}

/// What a client says of a folder.
#[derive(Default)]
struct Properties {
    name: Option<td_alloc::BudgetString>,
    place: Option<MailboxPlace>,
    order: Option<u32>,
    subscribed: Option<bool>,
}

/// The last place in the order that a folder may have, as RFC 8621 has it.
const ORDER: u32 = (1 << 31) - 1;

/// The state before and behind a change.
type States = (
    crate::ids::StoreEpoch,
    crate::format::Sequence,
    crate::format::Sequence,
);
type Expected = Option<(crate::ids::StoreEpoch, crate::format::Sequence)>;
impl Worker<'_, '_, '_, '_, '_> {
    pub(super) fn mailbox_set(
        &mut self,
        arguments: Range<u64>,
        maximum: usize,
    ) -> Result<Range<u64>, Error> {
        let (mutator, device) = self.mailboxes.ok_or(Error::UnknownMethod)?;
        let mut fields = Children::new(arguments, scan::Kind::Object)?;
        let (mut account, mut create, mut expected, mut destroy) = (None, None, None, None);
        let mut update = None;
        while let Some(item) = fields.next(self)? {
            match item.key.bytes() {
                b"accountId" => account = Some(self.push_string(&item)?),
                b"ifInState" if item.kind == scan::Kind::Null => (),
                b"ifInState" => expected = Some(self.push_string(&item)?),
                b"create" => create = Some(item),
                b"destroy" if item.kind == scan::Kind::Null => (),
                b"destroy" if item.kind == scan::Kind::Array => destroy = Some(item.range),
                b"update" if item.kind == scan::Kind::Null => (),
                b"update" => {
                    let mut folders = Children::new(item.range, scan::Kind::Object)?;
                    update = folders.next(self)?.map(|first| (first, folders));
                }
                b"onDestroyRemoveEmails" if !self.query_boolean(&item)? => (),
                _ => return Err(Error::InvalidArguments),
            }
        }
        let account = account.ok_or(Error::InvalidArguments)?;
        if account.wire_id()?.local() != Some(self.account) {
            return Err(Error::AccountNotFound);
        }
        let expected = expected
            .map(|value| {
                let text =
                    std::str::from_utf8(value.bytes()).map_err(|_| Error::InvalidArguments)?;
                let state = DataState::decode(text).map_err(|_| Error::StateMismatch)?;
                if state.account != self.account || state.kind != DataType::Mailbox {
                    return Err(Error::StateMismatch);
                }
                Ok((state.epoch, state.sequence))
            })
            .transpose()?;
        let maximum = maximum.min(MAX_MAILBOX_CREATES);
        let mut creates = td_alloc::BudgetVec::with_capacity(self.budget, maximum)
            .map_err(|_| Error::ResponseCapacity)?;
        if let Some(create) = create.filter(|item| item.kind != scan::Kind::Null) {
            if create.kind != scan::Kind::Object {
                return Err(Error::InvalidArguments);
            }
            let mut objects = Children::new(create.range, scan::Kind::Object)?;
            while let Some(item) = objects.next(self)? {
                if creates.len() == maximum {
                    return Err(Error::RequestTooLarge);
                }
                item.key.id()?;
                let folder = self.mailbox_properties(item.kind, item.range)?;
                creates
                    .try_push(Creation {
                        slot: 0,
                        key: item.key,
                        folder,
                    })
                    .map_err(|_| Error::ResponseCapacity)?;
            }
        }
        if let Some(range) = destroy {
            if Children::new(range.clone(), scan::Kind::Array)?
                .next(self)?
                .is_some()
            {
                if !creates.is_empty() || update.is_some() {
                    return Err(Error::InvalidArguments);
                }
                return self.mailbox_destroy(range, account, expected, maximum);
            }
        }
        if let Some(folders) = update {
            if !creates.is_empty() {
                return Err(Error::InvalidArguments);
            }
            return self.mailbox_update(folders, account, expected, maximum);
        }
        let mut bound = 256 + account.bytes().len() + 2 * DataState::WIRE_BYTES;
        for create in creates.iter() {
            bound = bound
                .checked_add(create.key.bytes().len() + 160)
                .ok_or(Error::ResponseCapacity)?;
        }
        if bound as u64 > self.available()? {
            return Err(Error::ResponseCapacity);
        }
        if creates.len() > crate::jmap_request::creation_ids::MAX_CREATED {
            return Err(Error::ResponseCapacity);
        }
        for create in creates.iter_mut() {
            create.slot = self.prepare_creation(create.key.bytes())?;
        }
        if bound as u64 > self.available()? {
            return Err(Error::ResponseCapacity);
        }
        let mut output = td_alloc::Buffer::filled(self.budget, bound, 0u8)
            .map_err(|_| Error::ResponseCapacity)?;
        let mut folders = td_alloc::BudgetVec::with_capacity(self.budget, creates.len())
            .map_err(|_| Error::ResponseCapacity)?;
        for create in creates.iter() {
            let folder = create.folder.as_ref();
            // Without a name it is none that may be.
            let name = folder.and_then(|folder| folder.name.as_deref());
            let new = NewMailbox {
                name: name.unwrap_or_default(),
                place: folder
                    .and_then(|folder| folder.place)
                    .unwrap_or(MailboxPlace::Top),
                order: folder.and_then(|folder| folder.order).unwrap_or(0),
                subscribed: folder.and_then(|folder| folder.subscribed).unwrap_or(true),
            };
            folders.try_push(new).map_err(|_| Error::ResponseCapacity)?;
        }
        let reserved = self
            .retention
            .reserve_mutation_output(bound)
            .map_err(Error::Storage)?;
        let request = MailboxCreateRequest {
            account: self.account,
            device,
            expected,
            folders: &folders,
            deadline: self.execution,
        };
        let complete = self
            .retention
            .with_mutation_meter(self.execution, |meter| {
                mutator.create_mailboxes(request, meter)
            })
            .map_err(|error| failure(error, expected.is_some(), creates.len()))?;
        let sequence = match complete.outcome {
            Ok(sequence) => sequence,
            Err(crate::store_fs::CommitError::Rejected(error)) => {
                return Err(failure(error.into(), expected.is_some(), creates.len()))
            }
            Err(crate::store_fs::CommitError::Indeterminate(_)) => {
                return Err(Error::ServerPartialFail)
            }
        };
        (|| {
        if complete.results.len() != creates.len() {
            return Err(Error::State);
        }
        let old = DataState {
            account: self.account,
            epoch: complete.before_epoch,
            kind: DataType::Mailbox,
            sequence: complete.before_sequence,
        };
        let new = DataState { sequence, ..old };
        let mut before = [0; DataState::WIRE_BYTES];
        let mut after = [0; DataState::WIRE_BYTES];
        let old = old.encode(&mut before).map_err(|_| Error::State)?;
        let new = new.encode(&mut after).map_err(|_| Error::State)?;
        let account = std::str::from_utf8(account.bytes()).map_err(|_| Error::State)?;
        let mut out = TextBuffer::new(&mut output);
        out.format(format_args!("{{\"accountId\":\"{account}\",\"oldState\":\"{old}\",\"newState\":\"{new}\",\"updated\":null,\"notUpdated\":null,\"destroyed\":null,\"notDestroyed\":null")).map_err(|_| Error::State)?;
        for errors in [false, true] {
            let field = if errors { "notCreated" } else { "created" };
            out.format(format_args!(",\"{field}\":"))
                .map_err(|_| Error::State)?;
            let mut first = true;
            for (create, result) in creates.iter().zip(complete.results.iter()) {
                if matches!(result, MailboxCreateResult::Created(_)) == errors {
                    continue;
                }
                out.append(if first { "{" } else { "," })
                    .map_err(|_| Error::State)?;
                first = false;
                let key = std::str::from_utf8(create.key.bytes()).map_err(|_| Error::State)?;
                out.format(format_args!("\"{key}\":"))
                    .map_err(|_| Error::State)?;
                let error = match result {
                    MailboxCreateResult::Created(id) => {
                        self.created.created(create.slot, *id)?;
                        let mut bytes = [0; wire::IdKind::WIRE_BYTES];
                        let id = wire::encode_id(*id, &mut bytes).map_err(|_| Error::State)?;
                        out.format(format_args!("{{\"id\":\"{id}\"}}"))
                            .map_err(|_| Error::State)?;
                        continue;
                    }
                    MailboxCreateResult::OverQuota => r#"{"type":"overQuota"}"#,
                    MailboxCreateResult::InvalidName => r#"{"type":"invalidProperties"}"#,
                    MailboxCreateResult::AlreadyExists => {
                        r#"{"type":"invalidProperties","properties":["name"]}"#
                    }
                    MailboxCreateResult::InvalidParent => {
                        r#"{"type":"invalidProperties","properties":["parentId"]}"#
                    }
                };
                out.append(error).map_err(|_| Error::State)?;
            }
            out.append(if first { "null" } else { "}" })
                .map_err(|_| Error::State)?;
        }
        out.append("}").map_err(|_| Error::State)?;
        let length = out.len();
        self.retention
            .finish_mutation_output(reserved, output.get(..length).ok_or(Error::State)?)
            .map_err(Error::Storage)
        })().map_err(|error| match error {
            Error::State => Error::ServerPartialFail,
            other => other,
        })
    }
    fn mailbox_destroy(
        &mut self,
        range: Range<u64>,
        account: Name,
        expected: Expected,
        maximum: usize,
    ) -> Result<Range<u64>, Error> {
        let (mutator, device) = self.mailboxes.ok_or(Error::UnknownMethod)?;
        let mut inputs = Children::new(range, scan::Kind::Array)?;
        let item = inputs.next(self)?.ok_or(Error::InvalidArguments)?;
        if maximum == 0 {
            return Err(Error::RequestTooLarge);
        }
        if inputs.next(self)?.is_some() {
            return Err(Error::InvalidArguments);
        }
        let id = self.push_string(&item)?;
        let mailbox = id.wire_id()?.local();
        let bound = 512 + account.bytes().len() + id.bytes().len() + 2 * DataState::WIRE_BYTES;
        if bound as u64 > self.available()? {
            return Err(Error::ResponseCapacity);
        }
        let mut output = td_alloc::Buffer::filled(self.budget, bound, 0u8)
            .map_err(|_| Error::ResponseCapacity)?;
        let reserved = self
            .retention
            .reserve_mutation_output(bound)
            .map_err(Error::Storage)?;
        let complete = self
            .retention
            .with_mutation_meter(self.execution, |meter| {
                mutator.delete_mailbox(
                    MailboxDeleteRequest {
                        account: self.account,
                        device,
                        expected,
                        mailbox,
                        deadline: self.execution,
                    },
                    meter,
                )
            })
            .map_err(|error| failure(error, expected.is_some(), 1))?;
        let sequence = match complete.outcome {
            Ok(sequence) => sequence,
            Err(crate::store_fs::CommitError::Rejected(error)) => {
                return Err(failure(error.into(), expected.is_some(), 1))
            }
            Err(crate::store_fs::CommitError::Indeterminate(_)) => {
                return Err(Error::ServerPartialFail)
            }
        };
        // What is done stays so, and an answer that cannot be written says that.
        let result = complete.result.ok_or(Error::ServerPartialFail)?;
        let id = std::str::from_utf8(id.bytes()).map_err(|_| Error::ServerPartialFail)?;
        let kind = match result {
            MailboxDeleteResult::Destroyed => None,
            MailboxDeleteResult::NotFound => Some("notFound"),
            MailboxDeleteResult::Forbidden => Some("forbidden"),
            MailboxDeleteResult::HasChild => Some("mailboxHasChild"),
            MailboxDeleteResult::HasEmail => Some("mailboxHasEmail"),
        };
        let states = (complete.before_epoch, complete.before_sequence, sequence);
        let rest = "\"updated\":null,\"notUpdated\":null,\"destroyed\":";
        let room = (&mut *output, reserved);
        match kind {
            None => self.mailbox_answer(
                room,
                &account,
                states,
                format_args!("{rest}[\"{id}\"],\"notDestroyed\":null"),
            ),
            Some(kind) => self.mailbox_answer(
                room,
                &account,
                states,
                format_args!("{rest}null,\"notDestroyed\":{{\"{id}\":{{\"type\":\"{kind}\"}}}}"),
            ),
        }
    }

    fn mailbox_update(
        &mut self,
        (first, mut others): (Item, Children),
        account: Name,
        expected: Expected,
        maximum: usize,
    ) -> Result<Range<u64>, Error> {
        let (mutator, device) = self.mailboxes.ok_or(Error::UnknownMethod)?;
        // A client that is told so asks for one at a time.
        if maximum == 0 || others.next(self)?.is_some() {
            return Err(Error::RequestTooLarge);
        }
        let mailbox = first.key.wire_id()?.local();
        let properties = self.mailbox_properties(first.kind, first.range)?;
        let id = first.key;
        let bound = 512 + account.bytes().len() + id.bytes().len() + 2 * DataState::WIRE_BYTES;
        if bound as u64 > self.available()? {
            return Err(Error::ResponseCapacity);
        }
        let mut output = td_alloc::Buffer::filled(self.budget, bound, 0u8)
            .map_err(|_| Error::ResponseCapacity)?;
        let reserved = self
            .retention
            .reserve_mutation_output(bound)
            .map_err(Error::Storage)?;
        let edit = properties.as_ref().map(|properties| MailboxEdit {
            name: properties.name.as_deref(),
            place: properties.place,
            order: properties.order,
            subscribed: properties.subscribed,
        });
        let request = MailboxEditRequest {
            account: self.account,
            device,
            expected,
            mailbox,
            edit,
            deadline: self.execution,
        };
        let complete = self
            .retention
            .with_mutation_meter(self.execution, |meter| mutator.edit_mailbox(request, meter))
            .map_err(|error| failure(error, expected.is_some(), 1))?;
        let sequence = match complete.outcome {
            Ok(sequence) => sequence,
            Err(crate::store_fs::CommitError::Rejected(error)) => {
                return Err(failure(error.into(), expected.is_some(), 1))
            }
            Err(crate::store_fs::CommitError::Indeterminate(_)) => {
                return Err(Error::ServerPartialFail)
            }
        };
        let id = std::str::from_utf8(id.bytes()).map_err(|_| Error::ServerPartialFail)?;
        let states = (complete.before_epoch, complete.before_sequence, sequence);
        let error = match complete.result {
            MailboxEditResult::Updated => None,
            MailboxEditResult::NotFound => Some(r#"{"type":"notFound"}"#),
            MailboxEditResult::Invalid => Some(r#"{"type":"invalidProperties"}"#),
            MailboxEditResult::InvalidName | MailboxEditResult::AlreadyExists => {
                Some(r#"{"type":"invalidProperties","properties":["name"]}"#)
            }
            MailboxEditResult::InvalidParent => {
                Some(r#"{"type":"invalidProperties","properties":["parentId"]}"#)
            }
        };
        let rest = "\"destroyed\":null,\"notDestroyed\":null,\"updated\":";
        let room = (&mut *output, reserved);
        match error {
            None => self.mailbox_answer(
                room,
                &account,
                states,
                format_args!("{rest}{{\"{id}\":null}},\"notUpdated\":null"),
            ),
            Some(error) => self.mailbox_answer(
                room,
                &account,
                states,
                format_args!("{rest}null,\"notUpdated\":{{\"{id}\":{error}}}"),
            ),
        }
    }

    /// The answer to a call that made no folder, whose change is known.
    fn mailbox_answer(
        &mut self,
        (output, reserved): (&mut [u8], MutationOutput),
        account: &Name,
        (epoch, before, after): States,
        rest: std::fmt::Arguments<'_>,
    ) -> Result<Range<u64>, Error> {
        let old = DataState {
            account: self.account,
            epoch,
            kind: DataType::Mailbox,
            sequence: before,
        };
        let new = DataState {
            sequence: after,
            ..old
        };
        let mut write = || {
            let (mut before, mut after) = ([0; DataState::WIRE_BYTES], [0; DataState::WIRE_BYTES]);
            let old = old.encode(&mut before).ok()?;
            let new = new.encode(&mut after).ok()?;
            let account = std::str::from_utf8(account.bytes()).ok()?;
            let mut out = TextBuffer::new(&mut *output);
            out.format(format_args!(
                "{{\"accountId\":\"{account}\",\"oldState\":\"{old}\",\"newState\":\"{new}\",\
                 \"created\":null,\"notCreated\":null,{rest}}}"
            ))
            .ok()?;
            Some(out.len())
        };
        let answer = write().and_then(|length| output.get(..length));
        let answer = answer.ok_or(Error::ServerPartialFail)?;
        self.retention
            .finish_mutation_output(reserved, answer)
            .map_err(Error::Storage)
    }

    /// What a client says of a folder; none if not all of it may be said.
    fn mailbox_properties(
        &mut self,
        kind: scan::Kind,
        range: Range<u64>,
    ) -> Result<Option<Properties>, Error> {
        if kind != scan::Kind::Object {
            return Ok(None);
        }
        let mut all = Properties::default();
        let mut fields = Children::new(range, scan::Kind::Object)?;
        let mut valid = true;
        while let Some(field) = fields.next(self)? {
            match (field.key.bytes(), field.kind) {
                (b"name", _) => {
                    all.name = self.mailbox_name(&field)?;
                    valid &= all.name.is_some();
                }
                (b"parentId", scan::Kind::Null) => all.place = Some(MailboxPlace::Top),
                (b"parentId", scan::Kind::String) => {
                    // No folder has an id that is none, or too long for one.
                    let id = match self.push_string(&field) {
                        Err(Error::InvalidArguments) => None,
                        id => id?.wire_id().ok().and_then(|id| id.local()),
                    };
                    all.place = Some(id.map_or(MailboxPlace::Nowhere, MailboxPlace::In));
                }
                (b"sortOrder", scan::Kind::Number) => match self.query_integer(&field) {
                    Ok(order) => {
                        all.order = u32::try_from(order).ok().filter(|order| *order <= ORDER);
                        valid &= all.order.is_some();
                    }
                    Err(Error::InvalidArguments) => valid = false,
                    Err(error) => return Err(error),
                },
                (b"isSubscribed", scan::Kind::Boolean) => {
                    all.subscribed = Some(self.query_boolean(&field)?);
                }
                _ => valid = false,
            }
        }
        Ok(valid.then_some(all))
    }
    /// None if it is no string.
    fn mailbox_name(&mut self, item: &Item) -> Result<Option<td_alloc::BudgetString>, Error> {
        const ENCODED: usize = crate::format::row::MAX_MAILBOX_NAME * 6 + 2;
        if item.kind != scan::Kind::String {
            return Ok(None);
        }
        let length = item
            .range
            .end
            .checked_sub(item.range.start)
            .ok_or(Error::State)?;
        // One that is too long is as little a name as the empty one.
        let budget = self.budget;
        let none = || {
            let empty = td_alloc::BudgetString::new(budget);
            empty.map(Some).map_err(|_| Error::ResponseCapacity)
        };
        if length > ENCODED as u64 {
            return none();
        }
        let mut bytes = [0; ENCODED];
        let input = bytes.get_mut(..length as usize).ok_or(Error::State)?;
        self.check()?;
        self.retention
            .read_at(item.range.start, input)
            .map_err(Error::Storage)?;
        let mut tokens = [arena::Token::EMPTY; 1];
        let document = arena::parse(
            input,
            &mut tokens,
            arena::ParseLimits {
                max_bytes: ENCODED,
                max_depth: 1,
                max_tokens: 1,
            },
        )
        .map_err(|_| Error::State)?;
        let value = document.root().as_string_bytes().ok_or(Error::State)?;
        if value.len() > crate::format::row::MAX_MAILBOX_NAME {
            return none();
        }
        let value = std::str::from_utf8(value).map_err(|_| Error::State)?;
        let mut name = td_alloc::BudgetString::with_capacity(self.budget, value.len())
            .map_err(|_| Error::ResponseCapacity)?;
        name.try_push_str(value)
            .map_err(|_| Error::ResponseCapacity)?;
        self.check()?;
        Ok(Some(name))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{
        admission::{logical::Cell, DiskLimits, ViewMode, WorkLimits},
        format::Sequence,
        ids::{AccountId, DeviceId, MailboxId, StoreEpoch},
        jmap_request::{dispatch, response, CORE, MAIL},
        limits::Limits,
        mailbox_mutation::ResultEntry,
        ownership::SlotState,
        ports::{self, Clock, Deadline, Tick, Time},
        store_fs::{tests::Fixture, MailboxResults, RequestSpool, ResponseCoordinator},
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use td_json::{json, Json};
    const ACCOUNT: AccountId = AccountId::from_bytes([1; 16]);
    const DEVICE: DeviceId = DeviceId::from_bytes([2; 16]);
    const MAILBOX: MailboxId = MailboxId::from_bytes([3; 16]);
    struct Now;
    impl Clock for Now {
        fn sample(&self) -> Result<Time, ports::Error> {
            Ok(Time {
                utc_ms: 1,
                monotonic: Tick(1),
            })
        }
    }
    struct Service {
        calls: AtomicUsize,
        result: MailboxDeleteResult,
        uncertain: bool,
    }
    impl MailboxMutator for Service {
        fn create_mailboxes(
            &self,
            request: MailboxCreateRequest<'_>,
            _: &mut Meter,
        ) -> Result<MailboxCreateCompletion, UploadError> {
            let names = request.folders.iter().map(|folder| folder.name);
            assert!(names.eq(["New", "", "New"]));
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(MailboxCreateCompletion {
                before_epoch: StoreEpoch::from_bytes([4; 16]),
                before_sequence: Sequence::from_u64(1),
                outcome: Ok(Sequence::from_u64(1)),
                results: MailboxResults::creations(&[
                    ResultEntry::OverQuota,
                    ResultEntry::InvalidName,
                    ResultEntry::AlreadyExists,
                ])?,
                admission_stopped: false,
            })
        }
        fn edit_mailbox(
            &self,
            _: MailboxEditRequest<'_>,
            _: &mut Meter,
        ) -> Result<MailboxEditCompletion, UploadError> {
            // Else than in the store it never comes to pass here.
            Err(ports::Error::Corrupt.into())
        }
        fn delete_mailbox(
            &self,
            request: MailboxDeleteRequest,
            meter: &mut Meter,
        ) -> Result<MailboxDeleteCompletion, UploadError> {
            assert_eq!(request.account, ACCOUNT);
            assert_eq!(request.device, DEVICE);
            assert_eq!(request.deadline, deadline(90));
            assert_eq!(meter.deadline(), deadline(100).into());
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(MailboxDeleteCompletion {
                before_epoch: StoreEpoch::from_bytes([4; 16]),
                before_sequence: Sequence::from_u64(1),
                outcome: if self.uncertain {
                    Err(crate::store_fs::CommitError::Indeterminate(
                        ports::Error::WriterStopped,
                    ))
                } else {
                    Ok(Sequence::from_u64(
                        if self.result == MailboxDeleteResult::Destroyed {
                            2
                        } else {
                            1
                        },
                    ))
                },
                result: (!self.uncertain).then_some(self.result),
                admission_stopped: self.uncertain,
            })
        }
    }
    fn deadline(n: u64) -> Deadline {
        Deadline::after(Tick(0), n).unwrap()
    }
    fn id(value: impl wire::LocalId) -> String {
        wire::encode_id(value, &mut [0; wire::IdKind::WIRE_BYTES])
            .unwrap()
            .to_owned()
    }
    fn run(mut args: Json, service: &Service) -> Json {
        let _ = args.insert("accountId", id(ACCOUNT));
        let input = json!({"using":[CORE, MAIL], "methodCalls":[["Mailbox/set", args, "call"]]});
        let fixture = Fixture::new();
        let mut root = fixture.locked();
        let clock = Arc::new(Now);
        let spool = RequestSpool::open(&mut root, clock.clone(), deadline(100)).unwrap();
        let resources = Limits::default().plan().unwrap();
        let disk = DiskLimits::default()
            .plan(
                &resources,
                WorkLimits::default(),
                ViewMode::OnlineBackground,
            )
            .unwrap();
        let mut slots = [const { SlotState::EMPTY }; 4];
        let mut cells = [const { Cell::EMPTY }; 4];
        let owner = ResponseCoordinator::new(spool, &disk, &mut slots, &mut cells, clock).unwrap();
        let retention = owner.retain_response(deadline(100)).unwrap();
        let request = dispatch::tests::request_with_capabilities(
            &input.to_string(),
            Limits::default(),
            &[CORE, MAIL],
        );
        let mut preflight =
            response::Preflight::new(request, "session", retention.maximum()).unwrap();
        while !preflight.step(&mut [0; 4096]).unwrap() {}
        let mut completed = dispatch::run_single_mailbox_set(
            preflight.finish().unwrap(),
            retention,
            deadline(90),
            ACCOUNT,
            DEVICE,
            service,
        )
        .unwrap();
        let mut encoder = completed.encoder().unwrap();
        while !encoder.count_step(&mut [0; 4096]).unwrap() {}
        let length = encoder.begin_output().unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 7];
            let progress = encoder.poll_output(&mut buffer).unwrap();
            bytes.extend_from_slice(&buffer[..progress.written]);
            if progress.complete {
                break;
            }
        }
        assert_eq!(encoder.finish().unwrap(), length);
        td_json::parse_slice(&bytes).unwrap()
    }
    #[test]
    fn mailbox_quota_refuses_creation_without_changing_state() {
        let service = Service {
            calls: AtomicUsize::new(0),
            result: MailboxDeleteResult::Destroyed,
            uncertain: false,
        };
        let response = run(
            json!({"create":{
                "c1":{"name":"New"}, "c2":{"name":""}, "c3":{"name":"New"}
            }}),
            &service,
        );
        let reply = &response["methodResponses"][0][1];
        assert_eq!(service.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            reply["notCreated"]["c1"]["type"].as_str(),
            Some("overQuota")
        );
        assert_eq!(
            reply["notCreated"]["c2"]["type"].as_str(),
            Some("invalidProperties")
        );
        assert_eq!(
            reply["notCreated"]["c3"]["type"].as_str(),
            Some("invalidProperties")
        );
        assert_eq!(
            reply["notCreated"]["c3"]["properties"][0].as_str(),
            Some("name")
        );
        assert!(reply["created"].is_null());
        assert!(!reply["oldState"].is_null());
        assert_eq!(reply["oldState"], reply["newState"]);
    }

    #[test]
    fn delete_refusals_and_unknown_commit_never_emit_destroyed() {
        for (result, kind) in [
            (MailboxDeleteResult::Destroyed, None),
            (MailboxDeleteResult::NotFound, Some("notFound")),
            (MailboxDeleteResult::Forbidden, Some("forbidden")),
            (MailboxDeleteResult::HasChild, Some("mailboxHasChild")),
            (MailboxDeleteResult::HasEmail, Some("mailboxHasEmail")),
        ] {
            let service = Service {
                calls: AtomicUsize::new(0),
                result,
                uncertain: false,
            };
            let response = run(
                json!({"destroy":[id(MAILBOX)], "onDestroyRemoveEmails":false}),
                &service,
            );
            let reply = &response["methodResponses"][0][1];
            assert_eq!(service.calls.load(Ordering::Relaxed), 1);
            if let Some(kind) = kind {
                assert_eq!(
                    reply["notDestroyed"][id(MAILBOX).as_str()]["type"].as_str(),
                    Some(kind)
                );
                assert!(reply["destroyed"].is_null());
                assert_eq!(reply["oldState"], reply["newState"]);
            } else {
                assert_eq!(reply["destroyed"], json!([id(MAILBOX)]));
                assert!(reply["notDestroyed"].is_null());
                assert_ne!(reply["oldState"], reply["newState"]);
            }
        }
        let service = Service {
            calls: AtomicUsize::new(0),
            result: MailboxDeleteResult::Destroyed,
            uncertain: true,
        };
        let response = run(json!({"destroy":[id(MAILBOX)]}), &service);
        assert_eq!(
            response["methodResponses"][0][1]["type"].as_str(),
            Some("serverPartialFail")
        );
        assert!(response["methodResponses"][0][1]["destroyed"].is_null());
    }
    #[test]
    fn invalid_or_unsupported_deletes_refuse_before_mutation() {
        let service = Service {
            calls: AtomicUsize::new(0),
            result: MailboxDeleteResult::Destroyed,
            uncertain: false,
        };
        for args in [
            json!({"destroy":[id(MAILBOX), id(MAILBOX)]}),
            json!({"destroy":[id(MAILBOX)], "create":{"a":{"name":"Other"}}}),
            json!({"destroy":[id(MAILBOX)], "update":{"other":{"name":"Other"}}}),
            json!({"destroy":[id(MAILBOX)],"onDestroyRemoveEmails":true}),
            json!({"destroy":[17]}),
            json!({"destroy":["bad id"]}),
            json!({"destroy":{}}),
        ] {
            let response = run(args, &service);
            assert_eq!(
                response["methodResponses"][0][1]["type"].as_str(),
                Some("invalidArguments"),
                "{response}"
            );
        }
        let response = run(
            json!({"destroy":[id(MAILBOX)],"ifInState":"invalid"}),
            &service,
        );
        assert_eq!(
            response["methodResponses"][0][1]["type"].as_str(),
            Some("stateMismatch")
        );
        assert_eq!(service.calls.load(Ordering::Relaxed), 0);
    }
}
