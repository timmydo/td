//! One account's mail, as one snapshot of the store shows it.
use super::{
    service::{capacity, folders, id, read_error, sequence_within, transient, uint, Service},
    RoleSocket,
};
use crate::{
    device_credentials::Presented,
    dkim, dmarc,
    email_response::EmailMetadata,
    format::{key::Key, row::BlobRow, Sequence},
    ids::{AccountId, BlobId, DeviceId, EmailId, MailboxId, StoreEpoch, ThreadId},
    mailbox_response::MailboxCounts,
    ports::{BlobReader, Error, ThreadEmail, ThreadEmails, ViewIdentity},
    sender_authentication::{stored, trace_name, Results},
    storage::{
        self, EmailPage, EmailQuery, EmailScope, Mailbox, Place, MAX_EMAIL_PAGE, MAX_MAILBOXES,
    },
    store_fs::{PinnedBlob, VerifiedSource},
    sync::{QueryState, QueryType},
};
use std::time::{Duration, Instant};
use td_alloc::{Budget, Buffer, Reservations};
use td_crypto::{Crypto, Digest, Provider, SystemEntropy};
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, known, singleton, Extent},
    write::{Role, Writer},
};

mod history;
mod search;
mod submissions;

/// The most emails one query for their stored values takes.
const EMAILS: usize = 16;
/// The most bytes one read of a body takes.
const PART: usize = 64 * 1024;

/// An email's stored values.
#[derive(Clone, Copy)]
struct Stored {
    email: EmailMetadata,
    row: BlobRow,
}

/// The time and id by which a list is ordered.
type Entry = (i64, [u8; 16]);
/// What an email query is about, and whether the earliest come first.
type Bounds = (EmailScope, Option<i64>, Option<i64>, bool);

/// Where a page of emails ended, for the page behind it.
struct Reached {
    bounds: Bounds,
    position: u64,
    last: Entry,
}

/// The mail of one account in one state. After a failure it reads nothing
/// more.
pub(crate) struct View<'a, 's> {
    db: &'a mut Writer<'s, RoleSocket>,
    service: &'a Service<'a>,
    device: &'a Presented,
    budget: &'a Budget,
    identity: ViewIdentity,
    end: Instant,
    /// When the snapshot was asked for, and how long it serves.
    began: Instant,
    pub(super) serves: Duration,
    /// How many snapshots there were before this one.
    snapshot: u64,
    /// The handles the snapshot has given, at most.
    handles: usize,
    /// The emails asked for last, those that do not exist left out.
    emails: [Option<Stored>; EMAILS],
    /// What the search index keeps of them, once that was asked for.
    texts: Option<[Option<search::Text>; EMAILS]>,
    found: Option<search::Found>,
    /// For the state there is now.
    reached: Option<Reached>,
    /// The same for a search, which goes on in another state.
    searched: Option<Reached>,
    /// Set once a search had to read a message.
    reading: Option<search::Reading>,
    /// `search_room` was asked for what `prefetch` reads next.
    ready: bool,
    moved: bool,
    failed: Option<snapshot::Error>,
    /// The device or the configuration is no longer admitted.
    refused: bool,
}

impl Service<'_> {
    /// Show `read` the mail of `account`, if the device may see it. What
    /// `read` returns is worth something only if this succeeds. If the store
    /// was busy or a limit was met it does, and says so itself: a request of
    /// several methods then has the answers of the others.
    pub(crate) fn view<V>(
        &self,
        account: AccountId,
        device: &Presented,
        end: Instant,
        entropy: &mut SystemEntropy,
        read: impl FnOnce(&mut View<'_, '_>) -> V,
    ) -> Result<V, Error> {
        let mut db = self.connect(Role::Frontend, end, entropy)?;
        let began = Instant::now();
        let mut told = None;
        let shown = self.read(&mut db, |db| {
            let identity = identity(db, self.epoch, account)?;
            if !admitted(db, account, device)? {
                return Ok(None);
            }
            let mut view = View {
                serves: Self::serves(db),
                db,
                service: self,
                device,
                budget: self.budget,
                identity,
                end,
                began,
                snapshot: 0,
                handles: 0,
                emails: [None; EMAILS],
                texts: None,
                found: None,
                reached: None,
                searched: None,
                reading: None,
                ready: false,
                moved: false,
                failed: None,
                refused: false,
            };
            let value = read(&mut view);
            match view.failed {
                // The connection is not used after a failure.
                Some(error) if transient(read_error(error)) => {
                    told = Some(value);
                    Err(error)
                }
                Some(error) => Err(error),
                None if view.refused => Ok(None),
                None => Ok(Some(value)),
            }
        });
        match told {
            Some(value) => Ok(value),
            None => shown?.ok_or(Error::Forbidden),
        }
    }
}

/// How far the account's history reaches in this snapshot.
pub(super) fn identity(
    db: &mut Writer<'_, RoleSocket>,
    epoch: StoreEpoch,
    account: AccountId,
) -> Result<ViewIdentity, snapshot::Error> {
    let args = [Arg::Value(Value::Bytes(account.as_bytes()))];
    let (last, floor) = singleton(db, "account_state", &args, |row| {
        Ok((uint(row, 0)?, uint(row, 1)?))
    })?
    .filter(|(last, floor)| floor <= last)
    .ok_or(snapshot::Error::Integrity)?;
    Ok(ViewIdentity {
        account,
        epoch,
        committed_sequence: Sequence::from_u64(last),
        history_floor: Sequence::from_u64(floor),
    })
}

/// The salt and the verifier of a device, and whether it may be used. An
/// unknown one looks like one that may not, so that both cost the same work.
pub(super) fn credential(
    db: &mut Writer<'_, RoleSocket>,
    account: AccountId,
    device: DeviceId,
) -> Result<([u8; 32], [u8; 32], bool), snapshot::Error> {
    let args = [account.as_bytes(), device.as_bytes()].map(|id| Arg::Value(Value::Bytes(id)));
    let stored = singleton(db, "device_credential", &args, |row| {
        match (row.get(0), row.get(1), row.get(2)) {
            (Some(Value::Bytes(salt)), Some(Value::Bytes(verifier)), Some(revoked)) => {
                Ok((digest(salt)?, digest(verifier)?, revoked.is_null()))
            }
            _ => Err(snapshot::Error::Integrity),
        }
    })?;
    Ok(stored.unwrap_or(([0; 32], [0; 32], false)))
}

pub(super) fn admitted(
    db: &mut Writer<'_, RoleSocket>,
    account: AccountId,
    device: &Presented,
) -> Result<bool, snapshot::Error> {
    let (salt, verifier, active) = credential(db, account, device.id())?;
    let matched = device
        .matches(account, &salt, &verifier)
        .map_err(|_| snapshot::Error::Integrity)?;
    Ok(matched && active)
}

pub(super) fn digest(bytes: &[u8]) -> Result<[u8; 32], snapshot::Error> {
    bytes.try_into().map_err(|_| snapshot::Error::Integrity)
}

pub(super) fn time(row: Row<'_>, column: usize) -> Result<i64, snapshot::Error> {
    match row.get(column) {
        Some(Value::Time(value)) => Ok(value),
        _ => Err(snapshot::Error::Integrity),
    }
}

fn text(row: Row<'_>, column: usize) -> Result<Option<&str>, snapshot::Error> {
    match row.get(column) {
        Some(Value::Text(value)) => Ok(Some(value)),
        Some(Value::Null) => Ok(None),
        _ => Err(snapshot::Error::Integrity),
    }
}

fn flag(row: Row<'_>, column: usize) -> Result<Option<bool>, snapshot::Error> {
    match row.get(column) {
        Some(Value::Bool(value)) => Ok(Some(value)),
        Some(Value::Null) => Ok(None),
        _ => Err(snapshot::Error::Integrity),
    }
}

fn word<T>(
    row: Row<'_>,
    column: usize,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, snapshot::Error> {
    text(row, column)?
        .map(|text| parse(text).ok_or(snapshot::Error::Integrity))
        .transpose()
}

/// Check when something in a list was changed, and in the list of a folder,
/// whose rows have a column more, when it came to be there.
fn listed_within(row: Row<'_>, column: usize, last: u64) -> Result<(), snapshot::Error> {
    sequence_within(row, column, last)?;
    if row.get(column + 1).is_some() {
        sequence_within(row, column + 1, last)?;
    }
    Ok(())
}

/// The id after `id` in the store's order.
pub(super) fn successor(id: [u8; 16]) -> Option<[u8; 16]> {
    u128::from_be_bytes(id)
        .checked_add(1)
        .map(u128::to_be_bytes)
}

/// The key after `(at, id)` in the store's order.
pub(super) fn next_key((at, id): (i64, [u8; 16])) -> Option<(i64, [u8; 16])> {
    match successor(id) {
        Some(id) => Some((at, id)),
        None => Some((at.checked_add(1)?, [0; 16])),
    }
}

impl View<'_, '_> {
    pub(crate) fn identity(&self) -> ViewIdentity {
        self.identity
    }

    pub(crate) fn check(&mut self) -> Result<(), Error> {
        if let Some(error) = self.failed {
            return Err(read_error(error));
        }
        if self.refused {
            return Err(Error::Forbidden);
        }
        if Instant::now() >= self.end {
            return Err(Error::Deadline);
        }
        Ok(())
    }

    fn keep<V>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<V, snapshot::Error>,
    ) -> Result<V, Error> {
        self.check()?;
        read(self).map_err(|error| {
            self.failed = Some(error);
            read_error(error)
        })
    }

    /// Make room for the handles of `count` more bodies or texts. The store
    /// gives one snapshot only so many, so the reader may go on in another,
    /// as long as the account has not changed. If it has, this fails, and
    /// `moved` says so: what began before has to be read again.
    fn room(&mut self, count: usize) -> Result<(), Error> {
        self.go_on(count, false)
    }

    /// Go on in a new snapshot, as `room` does, if the store will soon end
    /// this one. Whatever reads a next part of the account begins with this;
    /// what was prepared of it stays.
    pub(crate) fn fresh(&mut self) -> Result<(), Error> {
        self.go_on(0, self.old())
    }

    fn old(&self) -> bool {
        self.began.elapsed() >= self.serves
    }

    fn go_on(&mut self, count: usize, old: bool) -> Result<(), Error> {
        if self.turn(count, old)? {
            // They are not asked for now.
            self.handles = 0;
            self.found = None;
            self.moved = true;
            return Err(Error::Conflict);
        }
        Ok(())
    }

    /// Make room for what a search asks of `EMAILS` more emails, and go on
    /// even if the account has changed: the text of an email never does. The
    /// search finds what its first state had, but for what was removed since,
    /// and has to answer with that state, after which a client asks.
    pub(crate) fn search_room(&mut self) -> Result<(), Error> {
        self.search_turn()?;
        self.ready = true;
        Ok(())
    }

    fn search_turn(&mut self) -> Result<(), Error> {
        self.turn(2 * EMAILS, self.old())?;
        // Those handles are asked for one by one.
        self.handles -= 2 * EMAILS;
        Ok(())
    }

    /// The same between the emails it was asked for, whose texts and bodies
    /// take the time.
    pub(crate) fn search_on(&mut self) -> Result<(), Error> {
        if !self.old() {
            return Ok(());
        }
        let mut ids = [EmailId::from_bytes([0; 16]); EMAILS];
        let mut used = 0;
        for (id, stored) in ids.iter_mut().zip(self.emails.iter().flatten()) {
            *id = stored.email.email;
            used += 1;
        }
        self.search_room()?;
        // Without those that were removed since.
        self.prefetch(ids.get(..used).unwrap_or_default())
    }

    /// Whether the account changed before the snapshot in which there is room
    /// for `count` more handles. It is a new one if this is too `old`.
    fn turn(&mut self, count: usize, old: bool) -> Result<bool, Error> {
        self.check()?;
        self.handles += count;
        if self.handles <= self.service.schema.handles && !old {
            return Ok(false);
        }
        self.began = Instant::now();
        let now = self.keep(|view| {
            let account = view.identity.account;
            if !view.service.renew(view.db)? || !admitted(view.db, account, view.device)? {
                return Ok(None);
            }
            identity(view.db, view.identity.epoch, account).map(Some)
        })?;
        let Some(now) = now else {
            self.refused = true;
            return Err(Error::Forbidden);
        };
        self.snapshot += 1;
        self.handles = count;
        // The handles of the texts were those of the last snapshot.
        self.texts = None;
        let changed = std::mem::replace(&mut self.identity, now) != now;
        if changed {
            self.emails = [None; EMAILS];
            self.reached = None;
        }
        Ok(changed)
    }

    /// Whether the account changed since this was last asked, so that what
    /// failed may succeed if done again.
    pub(crate) fn moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    fn last(&self) -> u64 {
        self.identity.committed_sequence.number()
    }

    pub(crate) fn mailboxes(&mut self) -> Result<Vec<Mailbox>, Error> {
        self.fresh()?;
        self.keep(Self::read_mailboxes)
    }

    fn read_mailboxes(&mut self) -> Result<Vec<Mailbox>, snapshot::Error> {
        let (identity, budget) = (self.identity, self.budget);
        let mut list: Vec<Mailbox> = Vec::new();
        folders(self.db, "mailbox_list", identity.account, |row| {
            if list.len() == MAX_MAILBOXES {
                return Err(snapshot::Error::Capacity);
            }
            let copy = |text| td_alloc::string_in(budget, text).map_err(capacity);
            let mailbox = MailboxId::from_bytes(id(row, 0)?);
            let mailbox = Mailbox {
                id: mailbox,
                name: copy(text(row, 1)?.ok_or(snapshot::Error::Integrity)?)?,
                parent: match row.get(2) {
                    Some(Value::Null) => None,
                    _ => Some(MailboxId::from_bytes(id(row, 2)?)),
                },
                role: text(row, 3)?.map(copy).transpose()?,
                sort_order: u32::try_from(uint(row, 4)?).map_err(|_| snapshot::Error::Integrity)?,
                subscribed: flag(row, 5)?.ok_or(snapshot::Error::Integrity)?,
                changed: uint(row, 6)?,
                counts: MailboxCounts {
                    identity,
                    mailbox,
                    total_emails: 0,
                    unread_emails: 0,
                    total_threads: 0,
                    unread_threads: 0,
                },
            };
            td_alloc::push_in(budget, &mut list, mailbox).map_err(capacity)
        })?;
        folders(self.db, "mailbox_count_list", identity.account, |row| {
            let mailbox = MailboxId::from_bytes(id(row, 0)?);
            let at = list
                .binary_search_by_key(&mailbox, |row| row.id)
                .map_err(|_| snapshot::Error::Integrity)?;
            let counts = &mut list.get_mut(at).ok_or(snapshot::Error::Integrity)?.counts;
            counts.total_emails = uint(row, 1)?;
            counts.unread_emails = uint(row, 2)?;
            counts.total_threads = uint(row, 3)?;
            counts.unread_threads = uint(row, 4)?;
            Ok(())
        })?;
        list.iter()
            .try_for_each(|mailbox| mailbox.check(identity))
            .and_then(|()| storage::hierarchy(&list))
            .map_err(|_| snapshot::Error::Integrity)?;
        Ok(list)
    }

    /// Emails by received time, those of one time by id.
    pub(crate) fn query(&mut self, query: EmailQuery) -> Result<EmailPage, Error> {
        self.fresh()?;
        let reached = self.reached.take();
        let (page, reached) = self.keep(|view| view.read_query(query, reached))?;
        self.reached = reached;
        Ok(page)
    }

    /// A page of the query, and where it ended. It goes on from `reached` if
    /// that is where it begins.
    fn read_query(
        &mut self,
        query: EmailQuery,
        reached: Option<Reached>,
    ) -> Result<(EmailPage, Option<Reached>), snapshot::Error> {
        if query.limit > MAX_EMAIL_PAGE {
            return Err(snapshot::Error::Capacity);
        }
        let mut page = EmailPage {
            state: QueryState::current(self.identity, QueryType::Email),
            position: query.position,
            ids: Vec::new(),
            total: query.calculate_total.then_some(0),
            has_more: false,
        };
        let mailbox = match query.scope {
            EmailScope::All => None,
            EmailScope::Mailbox(mailbox) => Some(mailbox),
            EmailScope::Empty => return Ok((page, None)),
        };
        let Some(range) = Range::of(query.after, query.before) else {
            return Ok((page, None));
        };
        if query.calculate_total {
            page.total = Some(self.count(mailbox, range)?);
        }
        let bounds = (query.scope, query.after, query.before, query.ascending);
        let behind = reached
            .filter(|reached| (reached.bounds, reached.position) == (bounds, query.position))
            .map(|reached| reached.last);
        let skip = if behind.is_some() { 0 } else { query.position };
        let order = (query.ascending, skip, query.limit);
        let list = List::emails(mailbox);
        let (entries, more) = self.window(&list, range, order, behind)?;
        page.ids = self.ids(&entries, EmailId::from_bytes)?;
        page.has_more = more;
        let reached = entries.last().map(|last| Reached {
            bounds,
            position: query.position.saturating_add(entries.len() as u64),
            last: *last,
        });
        Ok((page, reached))
    }

    /// At most `limit` of what `list` has in `range`, `skip` of them left
    /// out, and whether there is more. The earliest come first if
    /// `ascending`. All of it comes behind `behind`, if that is given.
    fn window(
        &mut self,
        list: &List,
        range: Range,
        (ascending, skip, limit): (bool, u64, usize),
        behind: Option<Entry>,
    ) -> Result<(Vec<Entry>, bool), snapshot::Error> {
        let mut entries = td_alloc::with_capacity_in(self.budget, limit).map_err(capacity)?;
        let (mut at, mut more) = (0u64, false);
        let take = |next| {
            if at >= skip {
                if entries.len() == limit {
                    more = true;
                    return false;
                }
                entries.push(next);
            }
            at += 1;
            true
        };
        if ascending {
            self.ascending(list, range, behind, take)?;
        } else {
            self.descending(list, range, behind, take)?;
        }
        Ok((entries, more))
    }

    fn ids<I>(
        &self,
        entries: &[Entry],
        id: impl Fn([u8; 16]) -> I,
    ) -> Result<Vec<I>, snapshot::Error> {
        let mut ids = td_alloc::with_capacity_in(self.budget, entries.len()).map_err(capacity)?;
        for (_, entry) in entries {
            td_alloc::push_in(self.budget, &mut ids, id(*entry)).map_err(capacity)?;
        }
        Ok(ids)
    }

    /// Give `take` the entries of one page until it wants no more, and return
    /// the last row if there may be more.
    fn page(
        &mut self,
        list: &List,
        name: &str,
        rest: &[Value<'_>],
        take: &mut impl FnMut(Entry) -> bool,
    ) -> Result<Option<Entry>, snapshot::Error> {
        let account = self.identity.account;
        let last = self.last();
        let mut args = [Arg::Value(Value::Null); 5];
        let values = std::iter::once(Value::Bytes(account.as_bytes()))
            .chain(list.within.iter().map(|id| Value::Bytes(id)))
            .chain(rest.iter().copied());
        let mut used = 0;
        for (arg, value) in args.iter_mut().zip(values) {
            *arg = Arg::Value(value);
            used += 1;
        }
        let (mut end, mut more) = (None, true);
        let extent = snapshot::page(
            self.db,
            name,
            args.get(..used).ok_or(snapshot::Error::Integrity)?,
            |row| {
                listed_within(row, 2, last)?;
                let next = (time(row, 1)?, id(row, 0)?);
                end = Some(next);
                more = more && take(next);
                Ok(())
            },
        )?;
        Ok(end.filter(|_| more && extent == Extent::Cut))
    }

    fn ascending(
        &mut self,
        list: &List,
        mut range: Range,
        behind: Option<Entry>,
        mut take: impl FnMut(Entry) -> bool,
    ) -> Result<(), snapshot::Error> {
        let mut after = match behind.map(|last| range.resume(last)) {
            None => [0; 16],
            Some(Some(next)) => next,
            Some(None) => return Ok(()),
        };
        loop {
            let rest = [
                Value::Time(range.lower),
                Value::Bytes(&after),
                Value::Time(range.upper),
            ];
            let Some(last) = self.page(list, list.ascending, &rest, &mut take)? else {
                return Ok(());
            };
            let Some(next) = range.resume(last) else {
                return Ok(());
            };
            after = next;
        }
    }

    fn descending(
        &mut self,
        list: &List,
        mut range: Range,
        mut behind: Option<Entry>,
        mut take: impl FnMut(Entry) -> bool,
    ) -> Result<(), snapshot::Error> {
        while !range.is_empty() {
            let last = match behind.take() {
                Some(last) => Some(last),
                None => {
                    let rest = [Value::Time(range.upper), Value::Time(range.lower)];
                    self.page(list, list.descending, &rest, &mut take)?
                }
            };
            let Some((at, mut after)) = last else {
                return Ok(());
            };
            // The rest of what has the last one's time.
            loop {
                let mut stopped = false;
                let mut take = |next| {
                    let more = take(next);
                    stopped |= !more;
                    more
                };
                let rest = [Value::Time(at), Value::Bytes(&after)];
                let last = self.page(list, list.tie, &rest, &mut take)?;
                if stopped {
                    return Ok(());
                }
                match last {
                    Some((_, id)) => after = id,
                    None => break,
                }
            }
            let Some(upper) = at.checked_sub(1) else {
                return Ok(());
            };
            range.upper = upper;
        }
        Ok(())
    }

    fn count(
        &mut self,
        mailbox: Option<MailboxId>,
        mut range: Range,
    ) -> Result<u64, snapshot::Error> {
        let account = self.identity.account;
        let account = Value::Bytes(account.as_bytes());
        let mut total = 0;
        let mut after = [0; 16];
        loop {
            let (mut seen, mut last) = (0, None);
            let (lower, upper) = (Value::Time(range.lower), Value::Time(range.upper));
            let extent = if let Some(mailbox) = mailbox {
                let mailbox = Value::Bytes(mailbox.as_bytes());
                let args = [account, mailbox, lower, upper, Value::Bytes(&after)].map(Arg::Value);
                snapshot::page(self.db, "email_total_in", &args, |row| {
                    seen += 1;
                    last = Some((0, id(row, 0)?));
                    Ok(())
                })?
            } else {
                let args = [account, lower, Value::Bytes(&after), upper].map(Arg::Value);
                snapshot::page(self.db, "email_total", &args, |row| {
                    seen += 1;
                    last = Some((time(row, 0)?, id(row, 1)?));
                    Ok(())
                })?
            };
            total += seen;
            let Some(last) = last.filter(|_| extent == Extent::Cut) else {
                return Ok(total);
            };
            // A folder's emails come by id alone, all others by time first.
            let next = if mailbox.is_some() {
                successor(last.1)
            } else {
                range.resume(last)
            };
            let Some(next) = next else {
                return Ok(total);
            };
            after = next;
        }
    }

    /// Read the stored values of at most 16 emails ahead of their use.
    pub(crate) fn prefetch(&mut self, ids: &[EmailId]) -> Result<(), Error> {
        // A search has just looked at the snapshot's age, and goes on where
        // this would not.
        if !std::mem::take(&mut self.ready) {
            self.fresh()?;
        }
        self.keep(|view| view.read_emails(ids))
    }

    fn read_emails(&mut self, ids: &[EmailId]) -> Result<(), snapshot::Error> {
        self.emails = [None; EMAILS];
        self.texts = None;
        let mut keys = [Value::Null; EMAILS];
        for (key, id) in keys.iter_mut().zip(ids) {
            *key = Value::Bytes(id.as_bytes());
        }
        let keys = keys.get(..ids.len()).ok_or(snapshot::Error::Capacity)?;
        let (identity, last) = (self.identity, self.last());
        let args = [
            Arg::Value(Value::Bytes(identity.account.as_bytes())),
            Arg::Array(keys),
        ];
        let mut free = self.emails.iter_mut();
        known(self.db, "email_metadata", &args, (ids.len(), 1), |row| {
            for column in [4, 8, 9] {
                sequence_within(row, column, last)?;
            }
            let Some(Value::Bytes(sum)) = row.get(6) else {
                return Err(snapshot::Error::Integrity);
            };
            let blob = BlobRow {
                length: uint(row, 5)?,
                digest: digest(sum)?,
                created_at: time(row, 7)?,
            };
            *free.next().ok_or(snapshot::Error::Integrity)? = Some(Stored {
                email: EmailMetadata {
                    identity,
                    email: EmailId::from_bytes(id(row, 0)?),
                    blob: BlobId::from_bytes(id(row, 1)?),
                    thread: ThreadId::from_bytes(id(row, 2)?),
                    size: blob.length,
                    received_at: time(row, 3)?,
                },
                row: blob,
            });
            Ok(())
        })
    }

    fn stored(&mut self, email: EmailId) -> Result<Option<Stored>, Error> {
        let known = |view: &Self| {
            let mut emails = view.emails.iter().flatten();
            emails.find(|stored| stored.email.email == email).copied()
        };
        self.check()?;
        if known(self).is_none() {
            self.prefetch(&[email])?;
        }
        Ok(known(self))
    }

    /// How long a search looks on for what its answer need not have.
    pub(crate) fn searching(&self) -> Duration {
        self.service.schema.searching
    }

    /// Where in a list by time `email` is, under the same condition as
    /// `prefetched`.
    pub(crate) fn place(&self, email: EmailId) -> Option<Place> {
        let mut emails = self.emails.iter().flatten();
        let stored = emails.find(|stored| stored.email.email == email)?;
        Some((stored.email.received_at, email))
    }

    /// Whether `email` exists, of those that `prefetch` was asked for last.
    pub(crate) fn prefetched(&self, email: EmailId) -> bool {
        let mut emails = self.emails.iter().flatten();
        emails.any(|stored| stored.email.email == email)
    }

    pub(crate) fn email(&mut self, email: EmailId) -> Result<Option<EmailMetadata>, Error> {
        Ok(self.stored(email)?.map(|stored| stored.email))
    }

    /// The emails of a conversation after `after`, the oldest first.
    pub(crate) fn thread_emails(
        &mut self,
        thread: ThreadId,
        after: Option<ThreadEmail>,
        maximum: usize,
    ) -> Result<Option<ThreadEmails>, Error> {
        self.fresh()?;
        self.keep(|view| {
            let (identity, last) = (view.identity, view.last());
            let account = Value::Bytes(identity.account.as_bytes());
            let key = Value::Bytes(thread.as_bytes());
            let state = singleton(
                view.db,
                "thread_state",
                &[account, key].map(Arg::Value),
                |row| sequence_within(row, 0, last),
            )?;
            if state.is_none() {
                return Ok(None);
            }
            let mut list = ThreadEmails {
                identity,
                thread,
                emails: td_alloc::with_capacity_in(view.budget, maximum).map_err(capacity)?,
                has_more: false,
            };
            let mut range = Range {
                lower: i64::MIN,
                upper: i64::MAX,
            };
            let from = match after {
                None => Some([0; 16]),
                Some(after) => range.resume((after.received_at, *after.email.as_bytes())),
            };
            let Some(from) = from else {
                return Ok(Some(list));
            };
            let args = [account, key, Value::Time(range.lower), Value::Bytes(&from)];
            let args = args.map(Arg::Value);
            let extent = snapshot::page(view.db, "thread_emails", &args, |row| {
                sequence_within(row, 2, last)?;
                list.has_more = list.emails.len() == maximum;
                if !list.has_more {
                    list.emails.push(ThreadEmail {
                        received_at: time(row, 1)?,
                        email: EmailId::from_bytes(id(row, 0)?),
                    });
                }
                Ok(())
            })?;
            list.has_more |= extent == Extent::Cut;
            Ok(Some(list))
        })
    }

    /// The folders of `email` after `after`, and whether there are more.
    pub(crate) fn email_mailboxes(
        &mut self,
        email: EmailId,
        after: Option<MailboxId>,
        maximum: usize,
    ) -> Result<(Vec<MailboxId>, bool), Error> {
        self.fresh()?;
        self.keep(|view| {
            let mut values = td_alloc::with_capacity_in(view.budget, maximum).map_err(capacity)?;
            let mut more = false;
            let from = match after {
                None => [0; 16],
                Some(after) => match successor(*after.as_bytes()) {
                    Some(from) => from,
                    None => return Ok((values, false)),
                },
            };
            let account = view.identity.account;
            let last = view.last();
            let args = [
                Value::Bytes(account.as_bytes()),
                Value::Bytes(email.as_bytes()),
                Value::Bytes(&from),
            ]
            .map(Arg::Value);
            let extent = snapshot::page(view.db, "email_mailboxes_after", &args, |row| {
                sequence_within(row, 1, last)?;
                sequence_within(row, 2, last)?;
                more = values.len() == maximum;
                if !more {
                    values.push(MailboxId::from_bytes(id(row, 0)?));
                }
                Ok(())
            })?;
            Ok((values, more || extent == Extent::Cut))
        })
    }

    /// The keywords of `email` after `after`, and whether there are more.
    pub(crate) fn email_keywords(
        &mut self,
        email: EmailId,
        after: Option<&str>,
        maximum: usize,
    ) -> Result<(Vec<String>, bool), Error> {
        self.fresh()?;
        self.keep(|view| {
            let budget = view.budget;
            let mut values = td_alloc::with_capacity_in(budget, maximum).map_err(capacity)?;
            let mut more = false;
            let account = view.identity.account;
            let last = view.last();
            let args = [
                Value::Bytes(account.as_bytes()),
                Value::Bytes(email.as_bytes()),
                Value::Text(after.unwrap_or_default()),
            ]
            .map(Arg::Value);
            let extent = snapshot::page(view.db, "email_keywords_after", &args, |row| {
                sequence_within(row, 1, last)?;
                let keyword = text(row, 0)?.ok_or(snapshot::Error::Integrity)?;
                // It goes into the answer as it is.
                Key::Keyword(email, keyword)
                    .validate_local()
                    .map_err(|_| snapshot::Error::Integrity)?;
                more = values.len() == maximum;
                if !more {
                    values.push(td_alloc::string_in(budget, keyword).map_err(capacity)?);
                }
                Ok(())
            })?;
            Ok((values, more || extent == Extent::Cut))
        })
    }

    /// What this server found out about the sender when `email` arrived.
    pub(crate) fn authentication(
        &mut self,
        admission: &dyn Reservations,
        email: EmailId,
    ) -> Result<Option<Results>, Error> {
        self.fresh()?;
        self.keep(|view| {
            let account = view.identity.account;
            let ids = [Value::Bytes(email.as_bytes())];
            let args = [
                Arg::Value(Value::Bytes(account.as_bytes())),
                Arg::Array(&ids),
            ];
            let results = singleton(view.db, "email_authentications", &args, |row| {
                decode_results(admission, row)
            })?;
            let Some(mut results) = results else {
                return Ok(None);
            };
            let signatures = &mut results.dkim.signatures;
            td_alloc::reserve_vec_exact(admission, signatures, dkim::MAX_SIGNATURES)
                .map_err(capacity)?;
            let most = (dkim::MAX_SIGNATURES, 1);
            known(view.db, "email_signatures", &args, most, |row| {
                if uint(row, 1)? != signatures.len() as u64 {
                    return Err(snapshot::Error::Integrity);
                }
                signatures.push(decode_signature(admission, row)?);
                Ok(())
            })?;
            Ok(Some(results))
        })
    }

    /// The handle of a stored body.
    fn handle(&mut self, stored: &Stored) -> Result<[u8; 32], Error> {
        self.room(1)?;
        let blob = stored.email.blob;
        self.keep(|view| {
            let account = view.identity.account;
            let args = [account.as_bytes(), blob.as_bytes()];
            let args = args.map(|id| Arg::Value(Value::Bytes(id)));
            singleton(view.db, "blob_read", &args, |row| {
                let (Some(Value::Bytes(sum)), Some(Value::Blob(body))) = (row.get(1), row.get(4))
                else {
                    return Err(snapshot::Error::Integrity);
                };
                let kept = (uint(row, 0)?, digest(sum)?);
                if kept != (stored.row.length, stored.row.digest) {
                    return Err(snapshot::Error::Integrity);
                }
                Ok(*body)
            })?
            .ok_or(snapshot::Error::Integrity)
        })
    }

    /// Read the whole body of `email`, verified, or none without one.
    pub(crate) fn body<V>(
        &mut self,
        email: EmailId,
        read: impl FnOnce(&mut PinnedBlob<'_, '_>) -> V,
    ) -> Result<Option<V>, Error> {
        let Some(stored) = self.stored(email)? else {
            return Ok(None);
        };
        let length = usize::try_from(stored.row.length).map_err(|_| Error::Capacity)?;
        let mut bytes = Buffer::filled(self.budget, length, 0u8).map_err(|_| Error::Capacity)?;
        let handle = self.handle(&stored)?;
        self.keep(|view| read_body(view.db, &handle, &stored.row.digest, &mut bytes))?;
        let mut source = Body {
            bytes: &bytes,
            end: self.end,
        };
        let mut pin = PinnedBlob::from_verified(&mut source, stored.email.blob, stored.row)?;
        Ok(Some(read(&mut pin)))
    }

    /// Read the body of `email` only as far as `read` asks for it, which is
    /// to look at no more than its first `most` bytes. What is not read is
    /// not verified, nor is the rest then: a digest covers a whole body.
    pub(crate) fn beginning<V>(
        &mut self,
        email: EmailId,
        most: usize,
        read: impl FnOnce(&mut PinnedBlob<'_, '_>) -> V,
    ) -> Result<Option<V>, Error> {
        let Some(stored) = self.stored(email)? else {
            return Ok(None);
        };
        if stored.row.length <= PART as u64 {
            return self.body(email, read);
        }
        let most = usize::try_from(stored.row.length).map_or(most, |length| most.min(length));
        let bytes = Buffer::filled(self.budget, most, 0u8).map_err(|_| Error::Capacity)?;
        let handle = self.handle(&stored)?;
        let mut source = Beginning {
            view: self,
            handle,
            length: stored.row.length,
            bytes,
            have: 0,
        };
        let mut pin = PinnedBlob::from_beginning(&mut source, stored.email.blob, stored.row)?;
        Ok(Some(read(&mut pin)))
    }
}

/// The first bytes of a long body, read from the store as they are asked for.
struct Beginning<'v, 'a, 's> {
    view: &'v mut View<'a, 's>,
    handle: [u8; 32],
    length: u64,
    bytes: Buffer<u8>,
    /// How many of `bytes` have been read.
    have: usize,
}
impl BlobReader for Beginning<'_, '_, '_> {
    fn len(&self) -> u64 {
        self.length
    }
    fn read_at(&mut self, offset: u64, output: &mut [u8]) -> Result<usize, Error> {
        let from = usize::try_from(offset).map_err(|_| Error::Invalid)?;
        if offset > self.length {
            return Err(Error::Invalid);
        }
        if offset == self.length || output.is_empty() {
            return Ok(0);
        }
        while self.have <= from {
            let part = self.bytes.get_mut(self.have..).unwrap_or_default();
            let part = part.len().min(PART);
            let part = self.bytes.get_mut(self.have..self.have + part);
            let Some(part) = part.filter(|part| !part.is_empty()) else {
                // The reader was to be content with less.
                return Err(Error::Capacity);
            };
            let (handle, at) = (&self.handle, self.have as u64);
            self.have += self
                .view
                .keep(|view| match view.db.blob_read(handle, at, part) {
                    Ok(0) => Err(snapshot::Error::Integrity),
                    count => count.map_err(snapshot::Error::Client),
                })?;
        }
        let have = self.bytes.get(from..self.have).ok_or(Error::Invalid)?;
        let count = have.len().min(output.len());
        output
            .iter_mut()
            .zip(have)
            .for_each(|(out, byte)| *out = *byte);
        Ok(count)
    }
}
impl VerifiedSource for Beginning<'_, '_, '_> {
    fn check(&mut self) -> Result<(), Error> {
        self.view.check()
    }
}

/// Read a body into `bytes`, which are as long as it, and check its digest.
pub(super) fn read_body(
    db: &mut Writer<'_, RoleSocket>,
    handle: &[u8; 32],
    expected: &[u8; 32],
    bytes: &mut [u8],
) -> Result<(), snapshot::Error> {
    let mut hash = Provider.sha256().map_err(capacity)?;
    let mut done = 0usize;
    while let Some(rest) = bytes.get_mut(done..).filter(|rest| !rest.is_empty()) {
        let part = rest.len().min(PART);
        let part = rest.get_mut(..part).ok_or(snapshot::Error::Integrity)?;
        let count = db
            .blob_read(handle, done as u64, part)
            .map_err(snapshot::Error::Client)?;
        let read = part.get(..count).filter(|read| !read.is_empty());
        let read = read.ok_or(snapshot::Error::Integrity)?;
        hash.update(read).map_err(capacity)?;
        done += count;
    }
    if hash.finish().map_err(capacity)? != *expected {
        return Err(snapshot::Error::Integrity);
    }
    Ok(())
}

/// The statements that list something by its time and, at one time, by id.
struct List {
    /// A page from a time and id on.
    ascending: &'static str,
    /// A page from a time back.
    descending: &'static str,
    /// The rest of one time, after an id.
    tie: &'static str,
    /// The folder or identity all of the list belongs to.
    within: Option<[u8; 16]>,
}
impl List {
    fn emails(mailbox: Option<MailboxId>) -> Self {
        let (ascending, descending, tie) = if mailbox.is_some() {
            (
                "email_page_asc_in",
                "email_page_desc_in",
                "email_page_desc_tie_in",
            )
        } else {
            ("email_page_asc", "email_page_desc", "email_page_desc_tie")
        };
        Self {
            ascending,
            descending,
            tie,
            within: mailbox.map(|mailbox| *mailbox.as_bytes()),
        }
    }
}

/// The times a query asks for, both ends included.
#[derive(Clone, Copy)]
struct Range {
    lower: i64,
    upper: i64,
}
impl Range {
    /// From `after` on and before `before`. None if that leaves no time.
    fn of(after: Option<i64>, before: Option<i64>) -> Option<Self> {
        let range = Self {
            lower: after.unwrap_or(i64::MIN),
            upper: before.map_or(Some(i64::MAX), |before| before.checked_sub(1))?,
        };
        (!range.is_empty()).then_some(range)
    }
    fn is_empty(&self) -> bool {
        self.lower > self.upper
    }
    /// Start after `last`, and return the least id to accept at the new
    /// lower end, or none when nothing is left.
    fn resume(&mut self, (at, id): (i64, [u8; 16])) -> Option<[u8; 16]> {
        let (at, id) = next_key((at, id))?;
        self.lower = at;
        (!self.is_empty()).then_some(id)
    }
}

/// A verified body in memory.
pub(super) struct Body<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) end: Instant,
}
impl BlobReader for Body<'_> {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn read_at(&mut self, offset: u64, output: &mut [u8]) -> Result<usize, Error> {
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|offset| self.bytes.get(offset..))
            .ok_or(Error::Invalid)?;
        let count = rest.len().min(output.len());
        output
            .iter_mut()
            .zip(rest)
            .for_each(|(out, byte)| *out = *byte);
        Ok(count)
    }
}
impl VerifiedSource for Body<'_> {
    fn check(&mut self) -> Result<(), Error> {
        if Instant::now() >= self.end {
            return Err(Error::Deadline);
        }
        Ok(())
    }
}

/// A name the store kept; one that cannot stand in a trace field is damage.
fn name(
    admission: &dyn Reservations,
    row: Row<'_>,
    column: usize,
) -> Result<Option<String>, snapshot::Error> {
    text(row, column)?
        .map(|text| {
            if !trace_name(text) {
                return Err(snapshot::Error::Integrity);
            }
            td_alloc::string_in(admission, text).map_err(capacity)
        })
        .transpose()
}

fn decode_results(admission: &dyn Reservations, row: Row<'_>) -> Result<Results, snapshot::Error> {
    let damaged = snapshot::Error::Integrity;
    let policy = match (
        word(row, 8, stored::disposition)?,
        flag(row, 9)?,
        flag(row, 10)?,
    ) {
        (Some(disposition), Some(strict_spf), Some(strict_dkim)) => Some(dmarc::Requested {
            disposition,
            effective: None,
            strict_spf,
            strict_dkim,
        }),
        (None, None, None) => None,
        _ => return Err(damaged),
    };
    Ok(Results {
        spf: word(row, 1, stored::spf)?.ok_or(damaged)?,
        spf_domain: name(admission, row, 2)?,
        spf_helo: flag(row, 3)?.ok_or(damaged)?,
        dkim: dkim::Report {
            signatures: Vec::new(),
            incomplete: !flag(row, 4)?.ok_or(damaged)?,
            // Only the evaluation that produced the DMARC result uses it.
            unavailable: false,
        },
        dmarc: dmarc::Report {
            outcome: word(row, 5, stored::dmarc)?.ok_or(damaged)?,
            author: name(admission, row, 6)?,
            policy_domain: name(admission, row, 7)?,
            policy,
            aligned: word(row, 11, stored::identifier)?,
        },
    })
}

fn decode_signature(
    admission: &dyn Reservations,
    row: Row<'_>,
) -> Result<dkim::SignatureResult, snapshot::Error> {
    let damaged = snapshot::Error::Integrity;
    Ok(dkim::SignatureResult {
        outcome: word(row, 2, stored::dkim)?.ok_or(damaged)?,
        algorithm: word(row, 3, stored::algorithm)?,
        domain: name(admission, row, 4)?,
        selector: name(admission, row, 5)?,
        key_bits: match row.get(6) {
            Some(Value::Null) => None,
            _ => Some(u16::try_from(uint(row, 6)?).map_err(|_| damaged)?),
        },
    })
}
