//! Bounded value prefixes from the current immutable snapshot.
use super::{check_changed, copy_text, Error, Values};
use crate::postgres_probe::Client;
use crate::{
    format::key::Key,
    ids::{EmailId, MailboxId},
    ports::ViewIdentity,
};

const VALUES: usize = 9;
const _: () = assert!(VALUES == 9 && crate::postgres_body::MAX_METADATA_IDS == 16);

#[derive(Default)]
pub(super) struct Window {
    entries: Vec<Entry>,
}
struct Entry {
    email: EmailId,
    mailboxes: Option<Prefix<MailboxId>>,
    keywords: Option<Prefix<String>>,
}
struct Prefix<T> {
    values: Vec<T>,
    has_more: bool,
}
impl Window {
    pub(super) fn read(
        client: &Client,
        identity: ViewIdentity,
        emails: &[EmailId],
        mailboxes: bool,
        keywords: bool,
    ) -> Result<Self, Error> {
        if emails.len() > crate::postgres_body::MAX_METADATA_IDS {
            return Err(Error::Capacity);
        }
        let mut window = Self {
            entries: td_alloc::with_capacity_in(client, emails.len())
                .map_err(|_| Error::Capacity)?,
        };
        let mut ids =
            td_alloc::with_capacity_in(client, emails.len()).map_err(|_| Error::Capacity)?;
        for email in emails {
            if ids.contains(&email.as_bytes().as_slice()) {
                continue;
            }
            td_alloc::push_in(client, &mut ids, email.as_bytes().as_slice())
                .map_err(|_| Error::Capacity)?;
            td_alloc::push_in(
                client,
                &mut window.entries,
                Entry {
                    email: *email,
                    mailboxes: None,
                    keywords: None,
                },
            )
            .map_err(|_| Error::Capacity)?;
        }
        if ids.is_empty() {
            return Ok(window);
        }
        // Each bounded prefix occupies one protocol row, not one row per value.
        if mailboxes {
            let rows = client.query(
                "SELECT i.id,v.ids,v.changes,v.parents FROM unnest($2::bytea[]) i(id) CROSS JOIN LATERAL (SELECT COALESCE(array_agg(x.mailbox_id ORDER BY x.mailbox_id),'{}'::bytea[]) AS ids,COALESCE(array_agg(x.changed ORDER BY x.mailbox_id),'{}'::bytea[]) AS changes,COALESCE(array_agg(x.mailbox_changed ORDER BY x.mailbox_id),'{}'::bytea[]) AS parents FROM (SELECT m.mailbox_id,m.changed,b.changed AS mailbox_changed FROM td_mta.memberships m LEFT JOIN td_mta.mailboxes b ON b.account=m.account AND b.id=m.mailbox_id WHERE m.account=$1 AND m.email_id=i.id ORDER BY m.mailbox_id LIMIT 9) x) v ORDER BY i.id LIMIT 17",
                &[&identity.account.as_bytes().as_slice(), &ids],
            ).map_err(|_| Error::Database)?;
            if rows.len() != window.entries.len() {
                return Err(Error::Integrity);
            }
            let mut previous = None;
            for row in &rows {
                let email: &[u8] = row.try_get(0).map_err(|_| Error::Integrity)?;
                let email = EmailId::from_bytes(email.try_into().map_err(|_| Error::Integrity)?);
                if previous.is_some_and(|id| id >= email) {
                    return Err(Error::Integrity);
                }
                previous = Some(email);
                let entry = window
                    .entries
                    .iter_mut()
                    .find(|entry| entry.email == email)
                    .ok_or(Error::Integrity)?;
                let raw: td_postgres::Array<'_> = row.try_get(1).map_err(|_| Error::Integrity)?;
                let changes: td_postgres::Array<'_> =
                    row.try_get(2).map_err(|_| Error::Integrity)?;
                let parents: td_postgres::Array<'_> =
                    row.try_get(3).map_err(|_| Error::Integrity)?;
                entry.mailboxes = Some(mailbox_prefix(client, identity, raw, changes, parents)?);
            }
        }
        if keywords {
            let rows = client.query(
                "SELECT i.id,v.words,v.changes FROM unnest($2::bytea[]) i(id) CROSS JOIN LATERAL (SELECT COALESCE(array_agg(x.keyword ORDER BY x.keyword COLLATE \"C\"),'{}'::text[]) AS words,COALESCE(array_agg(x.changed ORDER BY x.keyword COLLATE \"C\"),'{}'::bytea[]) AS changes FROM (SELECT keyword,changed FROM td_mta.keywords WHERE account=$1 AND email_id=i.id ORDER BY keyword COLLATE \"C\" LIMIT 9) x) v ORDER BY i.id LIMIT 17",
                &[&identity.account.as_bytes().as_slice(), &ids],
            ).map_err(|_| Error::Database)?;
            if rows.len() != window.entries.len() {
                return Err(Error::Integrity);
            }
            let mut previous = None;
            for row in &rows {
                let email: &[u8] = row.try_get(0).map_err(|_| Error::Integrity)?;
                let email = EmailId::from_bytes(email.try_into().map_err(|_| Error::Integrity)?);
                if previous.is_some_and(|id| id >= email) {
                    return Err(Error::Integrity);
                }
                previous = Some(email);
                let entry = window
                    .entries
                    .iter_mut()
                    .find(|entry| entry.email == email)
                    .ok_or(Error::Integrity)?;
                let words: td_postgres::Array<'_> = row.try_get(1).map_err(|_| Error::Integrity)?;
                let changes: td_postgres::Array<'_> =
                    row.try_get(2).map_err(|_| Error::Integrity)?;
                entry.keywords = Some(keyword_prefix(client, identity, email, words, changes)?);
            }
        }
        Ok(window)
    }
    pub(super) fn mailboxes(
        &self,
        identity: ViewIdentity,
        email: EmailId,
        after: Option<MailboxId>,
        maximum: usize,
    ) -> Result<Option<Values<MailboxId>>, Error> {
        let Some(values) = self
            .entries
            .iter()
            .find(|entry| entry.email == email)
            .and_then(|entry| entry.mailboxes.as_ref())
        else {
            return Ok(None);
        };
        if values.has_more
            && after.is_some_and(|after| values.values.last().is_none_or(|last| after >= *last))
        {
            return Ok(None);
        }
        page(
            identity,
            email,
            values
                .values
                .iter()
                .filter(|value| after.is_none_or(|after| **value > after)),
            maximum,
            values.has_more,
            |value| Ok(*value),
        )
        .map(Some)
    }
    pub(super) fn keywords(
        &self,
        identity: ViewIdentity,
        email: EmailId,
        after: Option<&str>,
        maximum: usize,
    ) -> Result<Option<Values<String>>, Error> {
        let Some(values) = self
            .entries
            .iter()
            .find(|entry| entry.email == email)
            .and_then(|entry| entry.keywords.as_ref())
        else {
            return Ok(None);
        };
        if values.has_more
            && after.is_some_and(|after| {
                values
                    .values
                    .last()
                    .is_none_or(|last| after >= last.as_str())
            })
        {
            return Ok(None);
        }
        page(
            identity,
            email,
            values
                .values
                .iter()
                .filter(|value| after.is_none_or(|after| value.as_str() > after)),
            maximum,
            values.has_more,
            |value| copy_text(value),
        )
        .map(Some)
    }
}
fn mailbox_prefix(
    admission: &impl td_alloc::Reservations,
    identity: ViewIdentity,
    raw: td_postgres::Array<'_>,
    changes: td_postgres::Array<'_>,
    parents: td_postgres::Array<'_>,
) -> Result<Prefix<MailboxId>, Error> {
    if raw.len() > VALUES || raw.len() != changes.len() || raw.len() != parents.len() {
        return Err(Error::Integrity);
    }
    let mut ids = [MailboxId::from_bytes([0; 16]); VALUES];
    let ids = ids.get_mut(..raw.len()).ok_or(Error::Integrity)?;
    let mut previous = None;
    for (((slot, id), changed), parent) in ids
        .iter_mut()
        .zip(raw.iter::<&[u8]>())
        .zip(changes.iter::<&[u8]>())
        .zip(parents.iter::<&[u8]>())
    {
        let id = MailboxId::from_bytes(
            id.map_err(|_| Error::Integrity)?
                .try_into()
                .map_err(|_| Error::Integrity)?,
        );
        check_changed(changed.map_err(|_| Error::Integrity)?, identity)?;
        check_changed(parent.map_err(|_| Error::Integrity)?, identity)?;
        if previous.is_some_and(|last| last >= id) {
            return Err(Error::Integrity);
        }
        previous = Some(id);
        *slot = id;
    }
    Ok(Prefix {
        has_more: ids.len() == VALUES,
        values: td_alloc::copy_vec(admission, ids).map_err(|_| Error::Capacity)?,
    })
}

fn keyword_prefix(
    admission: &impl td_alloc::Reservations,
    identity: ViewIdentity,
    email: EmailId,
    words: td_postgres::Array<'_>,
    changes: td_postgres::Array<'_>,
) -> Result<Prefix<String>, Error> {
    if words.len() > VALUES || words.len() != changes.len() {
        return Err(Error::Integrity);
    }
    let mut borrowed = [""; VALUES];
    let borrowed = borrowed.get_mut(..words.len()).ok_or(Error::Integrity)?;
    let mut previous = None;
    for ((slot, value), changed) in borrowed
        .iter_mut()
        .zip(words.iter::<&str>())
        .zip(changes.iter::<&[u8]>())
    {
        let value = value.map_err(|_| Error::Integrity)?;
        check_changed(changed.map_err(|_| Error::Integrity)?, identity)?;
        Key::Keyword(email, value)
            .validate_local()
            .map_err(|_| Error::Integrity)?;
        if previous.is_some_and(|last| last >= value) {
            return Err(Error::Integrity);
        }
        previous = Some(value);
        *slot = value;
    }
    let mut values =
        td_alloc::with_capacity_in(admission, borrowed.len()).map_err(|_| Error::Capacity)?;
    for word in borrowed {
        let value = td_alloc::string_in(admission, word).map_err(|_| Error::Capacity)?;
        td_alloc::push_in(admission, &mut values, value).map_err(|_| Error::Capacity)?;
    }
    Ok(Prefix {
        has_more: values.len() == VALUES,
        values,
    })
}

fn page<'a, T: 'a>(
    identity: ViewIdentity,
    email: EmailId,
    mut items: impl Iterator<Item = &'a T>,
    maximum: usize,
    known_more: bool,
    copy: impl Fn(&T) -> Result<T, Error>,
) -> Result<Values<T>, Error> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(maximum.min(VALUES))
        .map_err(|_| Error::Capacity)?;
    for value in items.by_ref().take(maximum) {
        values.push(copy(value)?);
    }
    Ok(Values {
        identity,
        email,
        values,
        has_more: known_more || items.next().is_some(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        format::Sequence,
        ids::{AccountId, StoreEpoch},
    };
    use td_postgres::{oid, Array, Decode};

    fn array(element: u32, fields: &[Option<&[u8]>]) -> Vec<u8> {
        let mut encoded = Vec::new();
        for header in [1, 1, element, fields.len() as u32, 1] {
            encoded.extend_from_slice(&header.to_be_bytes());
        }
        for field in fields {
            let length = field.map_or(-1, |field| field.len() as i32);
            encoded.extend_from_slice(&length.to_be_bytes());
            if let Some(bytes) = field {
                encoded.extend_from_slice(bytes);
            }
        }
        encoded
    }
    #[test]
    fn decoded_prefixes_validate_order_nulls_and_changes_before_retaining() {
        let identity = ViewIdentity {
            account: AccountId::from_bytes([1; 16]),
            epoch: StoreEpoch::from_bytes([2; 16]),
            committed_sequence: Sequence::from_u64(5),
            history_floor: Sequence::default(),
        };
        let email = EmailId::from_bytes([3; 16]);
        let changes = array(oid::BYTEA, &[Some(1u64.to_be_bytes().as_slice()); 2]);
        let changes = Array::decode(oid::BYTEA_ARRAY, Some(&changes)).unwrap();
        let mailboxes = array(oid::BYTEA, &[Some(&[1; 16]), Some(&[2; 16])]);
        let mailboxes = Array::decode(oid::BYTEA_ARRAY, Some(&mailboxes)).unwrap();
        assert_eq!(
            mailbox_prefix(
                &td_alloc::Alloc::new(0),
                identity,
                mailboxes,
                changes,
                changes
            )
            .err(),
            Some(Error::Capacity)
        );
        assert_eq!(
            mailbox_prefix(
                &td_alloc::Alloc::new(1),
                identity,
                mailboxes,
                changes,
                changes
            )
            .unwrap()
            .values
            .len(),
            2
        );
        let missing_parent = array(oid::BYTEA, &[Some(&1u64.to_be_bytes()), None]);
        let parents = Array::decode(oid::BYTEA_ARRAY, Some(&missing_parent)).unwrap();
        assert_eq!(
            mailbox_prefix(
                &td_alloc::Alloc::new(0),
                identity,
                mailboxes,
                changes,
                parents
            )
            .err(),
            Some(Error::Integrity)
        );
        let keywords = array(oid::TEXT, &[Some(b"blue"), Some(b"green")]);
        let keywords = Array::decode(oid::TEXT_ARRAY, Some(&keywords)).unwrap();
        for attempts in 0..3 {
            assert_eq!(
                keyword_prefix(
                    &td_alloc::Alloc::new(attempts),
                    identity,
                    email,
                    keywords,
                    changes
                )
                .err(),
                Some(Error::Capacity)
            );
        }
        assert_eq!(
            keyword_prefix(&td_alloc::Alloc::new(3), identity, email, keywords, changes)
                .unwrap()
                .values,
            ["blue", "green"]
        );
        let unordered = array(oid::TEXT, &[Some(b"green"), Some(b"blue")]);
        let unordered = Array::decode(oid::TEXT_ARRAY, Some(&unordered)).unwrap();
        assert_eq!(
            keyword_prefix(
                &td_alloc::Alloc::new(0),
                identity,
                email,
                unordered,
                changes
            )
            .err(),
            Some(Error::Integrity)
        );
    }
}
