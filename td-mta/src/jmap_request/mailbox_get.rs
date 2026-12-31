//! Retained Mailbox/get; live capability admission remains separate.
use super::{get_ids::Requested, push::Children, Error, Worker};
use crate::{
    ids::MailboxId,
    mailbox_response::{self, Projection, Rights},
    ports,
    sync::{DataState, DataType},
};
use std::ops::Range;
use td_json::scan;

pub(super) fn storage(error: ports::Error) -> Error {
    match error {
        ports::Error::Deadline => Error::ExecutionDeadline,
        ports::Error::Capacity => Error::StorageCapacity,
        ports::Error::Busy => Error::StorageBusy,
        error => Error::Storage(error),
    }
}
impl Worker<'_, '_, '_, '_, '_> {
    pub(super) fn mailbox_get(
        &mut self,
        arguments: Range<u64>,
        maximum: usize,
    ) -> Result<Range<u64>, Error> {
        let mut fields = Children::new(arguments, scan::Kind::Object)?;
        let (mut account, mut ids, mut properties) = (None, None, None);
        while let Some(item) = fields.next(self)? {
            match item.key.bytes() {
                b"accountId" => account = Some(item),
                b"ids" => ids = Some(item),
                b"properties" => properties = Some(item),
                _ => return Err(Error::InvalidArguments),
            }
        }
        let account = self.push_string(&account.ok_or(Error::InvalidArguments)?)?;
        let account_id = account.wire_id()?.local();
        let mut projection = Projection::all();
        if let Some(properties) = properties.filter(|item| item.kind != scan::Kind::Null) {
            projection = Projection::id_only();
            let mut children = Children::new(properties.range, scan::Kind::Array)?;
            while let Some(item) = children.next(self)? {
                let name = self.push_string(&item)?;
                projection
                    .include(
                        std::str::from_utf8(name.bytes()).map_err(|_| Error::InvalidArguments)?,
                    )
                    .map_err(|_| Error::InvalidArguments)?;
            }
        }
        let all = ids
            .as_ref()
            .is_none_or(|item| item.kind == scan::Kind::Null);
        let mut requested =
            self.get_ids::<MailboxId>(ids.filter(|item| item.kind != scan::Kind::Null), maximum)?;
        if account_id != Some(self.account) {
            return Err(Error::AccountNotFound);
        }
        self.check()?;
        if let Some(view) = self.read.take() {
            let result = self.mailbox_rows(view, &account, &mut requested, all, projection);
            self.read = Some(view);
            return result;
        }
        Err(Error::Storage(crate::ports::Error::Invalid))
    }

    fn mailbox_rows(
        &mut self,
        view: &mut dyn super::MailRead,
        account: &super::push::Name,
        requested: &mut td_alloc::BudgetVec<Requested<MailboxId>>,
        all: bool,
        projection: Projection,
    ) -> Result<Range<u64>, Error> {
        view.check()?;
        let identity = view.identity();
        if identity.account != self.account {
            return Err(Error::State);
        }
        let rows = view.mailboxes()?;
        let mut state_bytes = [0; DataState::WIRE_BYTES];
        let state = DataState {
            account: identity.account,
            epoch: identity.epoch,
            kind: DataType::Mailbox,
            sequence: identity.committed_sequence,
        }
        .encode(&mut state_bytes)
        .map_err(|_| Error::State)?;
        let start = self.retention.len();
        self.append(br#"{"accountId":"#)?;
        self.push_id(account)?;
        self.append(br#","state":""#)?;
        self.append(state.as_bytes())?;
        self.append(br#"","list":["#)?;
        let mut output =
            td_alloc::Buffer::filled(self.budget, mailbox_response::MAX_OBJECT_BYTES, 0u8)
                .map_err(|_| Error::ResponseCapacity)?;
        let mut first = true;
        let count = if all { rows.len() } else { requested.len() };
        for index in 0..count {
            self.check()?;
            let place = if all {
                Some(index)
            } else {
                let id = requested.get(index).and_then(|item| item.id);
                id.and_then(|id| rows.binary_search_by_key(&id, |row| row.id).ok())
            };
            let Some(row) = place.and_then(|place| rows.get(place)) else {
                continue;
            };
            let length = mailbox_response::encode_object(
                mailbox_response::Object {
                    identity,
                    id: row.id,
                    row: row.row(),
                    counts: Some(&row.counts),
                },
                projection,
                Rights {
                    may_read_items: true,
                    may_add_items: self.email_updates,
                    may_remove_items: self.email_updates,
                    may_set_seen: self.email_updates,
                    may_set_keywords: self.email_updates,
                    may_create_child: self.email_updates,
                    may_rename: self.email_updates,
                    may_delete: self.email_updates && row.role.is_none(),
                    may_submit: false,
                },
                &mut output,
            )
            .map_err(storage)?;
            if !first {
                self.append(b",")?;
            }
            first = false;
            self.append(output.get(..length).ok_or(Error::State)?)?;
            if let Some(item) = requested.get_mut(index) {
                item.found = true;
            }
        }
        self.append(br#"],"notFound":["#)?;
        self.get_not_found(requested)?;
        self.append(b"]}")?;
        view.check()?;
        self.check()?;
        let end = self.retention.publish().map_err(Error::Storage)?;
        Ok(start..end)
    }
}
