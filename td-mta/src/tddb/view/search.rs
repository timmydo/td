//! Searching what messages say: the emails whose text may hold a term, from
//! the store's index, and the text kept there to match a query against.
use super::{
    super::service::{capacity, id, uint},
    digest, flag, listed_within, successor, time, Bounds, Entry, Range, Reached, View, EMAILS,
    PART,
};
use crate::{
    admission::work::{Charge, Meter, Stop},
    ids::{EmailId, MailboxId},
    jmap_request::dispatch::{Error as SearchError, SearchFields},
    ports::{Clock, Error, Tick, ViewIdentity},
    search_index,
    storage::{EmailPage, EmailQuery, EmailScope, Place, MAX_EMAIL_PAGE},
    sync::{QueryState, QueryType},
};
use td_alloc::{BudgetVec, Buffer};
use td_db_client::wire::{Arg, Row};
use td_db_types::Value;
use td_mime::time::Deadline;
use td_mta_schema::snapshot::{self, known, Extent};

const VERSION: Value<'static> = Value::Uint(SearchFields::VERSION as u64);
/// The longest term the index takes.
const TERM: usize = 4096;
/// The emails of one text the index gives before they are asked for by id.
const TOGETHER: usize = 16;
/// The searches of one request may read messages that the index lacks for as
/// much as this many of the costliest cost, and for half of their time.
const MESSAGES: u64 = 8;

type Id = [u8; 16];
/// As many as the account has. Their memory counts against the budget.
type Emails = BudgetVec<(i64, Id)>;

/// The text kept of one message, and the message it was taken from.
#[derive(Clone, Copy)]
pub(super) struct Text {
    blob: Id,
    length: u64,
    digest: [u8; 32],
    fields: [u8; 32],
    expected: [u8; 32],
    /// The message may hold more.
    incomplete: bool,
}

/// The emails one search is about, in its order.
pub(super) struct Found {
    /// The state the first page was read in. The others belong to it.
    identity: ViewIdentity,
    /// The snapshot `open` was read in.
    snapshot: u64,
    bounds: Bounds,
    term: String,
    behind: Option<Entry>,
    /// None if they are too many to be told apart from all others. Those
    /// before `start` are not behind `behind`.
    list: Option<Emails>,
    start: usize,
    /// Those in `list` whose text in the index, if it has one, lacks the term,
    /// in the order of their ids.
    open: BudgetVec<Id>,
}

/// What is left for reading messages that the index lacks.
pub(super) struct Reading {
    end: Tick,
    left: Charge,
}

impl View<'_, '_> {
    #[cfg(test)]
    pub(crate) fn search_candidates(
        &mut self,
        query: EmailQuery,
        term: Option<&str>,
    ) -> Result<EmailPage, Error> {
        self.search_behind(query, term, None)
    }

    /// The emails that may hold `term`: those whose kept text does, and those
    /// without one. Without a term these are all the query is about. They come
    /// behind `behind`, and `query.position` counts from there.
    pub(crate) fn search_behind(
        &mut self,
        query: EmailQuery,
        term: Option<&str>,
        behind: Option<Place>,
    ) -> Result<EmailPage, Error> {
        // A state is told with the first page alone.
        if query.position == 0 {
            self.fresh()?;
        } else {
            self.search_turn()?;
        }
        let behind = behind.map(|(time, email)| (time, *email.as_bytes()));
        let Some(term) = term else {
            self.found = None;
            return self.keep(|view| view.search_all(query, behind));
        };
        // What holds the term holds its beginning.
        let term = term.get(..term.floor_char_boundary(TERM)).unwrap_or(term);
        let bounds = (query.scope, query.after, query.before, query.ascending);
        self.keep(|view| {
            let same = |found: &Found| {
                let state = query.position > 0 || found.identity == view.identity;
                state && (found.bounds, found.behind) == (bounds, behind) && found.term == term
            };
            let found = match view.found.take().filter(same) {
                Some(found) => found,
                None => {
                    let mut open = BudgetVec::new(view.budget).map_err(capacity)?;
                    let list = view.find(&query, term, &mut open)?;
                    let order = |(time, id): Entry| {
                        // Emails of one time are in the order of their ids.
                        let time = i128::from(time);
                        (if query.ascending { time } else { -time }, id)
                    };
                    let before =
                        |entry: &Entry| behind.is_some_and(|last| order(*entry) <= order(last));
                    Found {
                        identity: view.identity,
                        snapshot: view.snapshot,
                        bounds,
                        term: td_alloc::string_in(view.budget, term).map_err(capacity)?,
                        start: list.as_ref().map_or(0, |list| list.partition_point(before)),
                        behind,
                        list,
                        open,
                    }
                }
            };
            let page = match &found.list {
                Some(list) => view.cut(&query, list.get(found.start..).unwrap_or_default()),
                None => view.search_all(query, behind),
            };
            view.found = Some(found);
            page
        })
    }

    /// A page of all the query is about. It goes on where the last one ended
    /// whatever has come or gone since.
    fn search_all(
        &mut self,
        query: EmailQuery,
        behind: Option<Entry>,
    ) -> Result<EmailPage, snapshot::Error> {
        let reached = if query.position == 0 {
            behind.map(|last| Reached {
                bounds: (query.scope, query.after, query.before, query.ascending),
                position: 0,
                last,
            })
        } else {
            self.searched.take()
        };
        let (page, reached) = self.read_query(query, reached)?;
        self.searched = reached;
        Ok(page)
    }

    /// Whether the index has only a part of `email`, in which the last search
    /// was told that the term is not. In another snapshot it may have the part
    /// since, and then only the part itself says whether the term is there.
    pub(crate) fn search_incomplete(&mut self, email: EmailId) -> Result<bool, Error> {
        let open = |found: &Found| {
            found.snapshot == self.snapshot && found.open.binary_search(email.as_bytes()).is_ok()
        };
        if !self.found.as_ref().is_some_and(open) {
            return Ok(false);
        }
        Ok(self.text(email)?.is_some_and(|text| text.incomplete))
    }

    /// What reading the next message may cost: no more than half of the time
    /// there is for all of them, so that one does not take it from the rest.
    pub(crate) fn reading(&mut self, work: &Meter, clock: &dyn Clock) -> Result<Meter, Error> {
        let now = clock.monotonic()?;
        let half = |end: Tick| Tick(now.0.saturating_add(end.0.saturating_sub(now.0) / 2));
        // What adding a message to the index may cost, reading it here may.
        let one = self.service.schema.reading;
        let all = self.reading.get_or_insert_with(|| Reading {
            end: half(work.deadline().tick()),
            left: Charge {
                io_bytes: MESSAGES * one.io_bytes,
                records: MESSAGES * one.records,
                output_bytes: MESSAGES * one.output_bytes,
                unlinks: 0,
            },
        });
        let own = Charge {
            io_bytes: one.io_bytes.min(all.left.io_bytes),
            records: one.records.min(all.left.records),
            output_bytes: one.output_bytes.min(all.left.output_bytes),
            unlinks: 0,
        };
        Ok(Meter::new(Deadline::at(half(all.end)), own))
    }

    /// Count what reading a message cost: `given` before, and `left` after.
    pub(crate) fn have_read(&mut self, given: Charge, left: Charge) {
        if let Some(all) = &mut self.reading {
            let spend = |all: &mut u64, given: u64, left: u64| {
                *all = all.saturating_sub(given.saturating_sub(left));
            };
            spend(&mut all.left.io_bytes, given.io_bytes, left.io_bytes);
            spend(&mut all.left.records, given.records, left.records);
            spend(
                &mut all.left.output_bytes,
                given.output_bytes,
                left.output_bytes,
            );
        }
    }

    fn cut(&self, query: &EmailQuery, list: &[(i64, Id)]) -> Result<EmailPage, snapshot::Error> {
        if query.limit > MAX_EMAIL_PAGE {
            return Err(snapshot::Error::Capacity);
        }
        let from = usize::try_from(query.position).unwrap_or(usize::MAX);
        let rest = list.get(from..).unwrap_or_default();
        let mut ids = td_alloc::with_capacity_in(self.budget, query.limit).map_err(capacity)?;
        ids.extend(
            rest.iter()
                .take(query.limit)
                .map(|(_, id)| EmailId::from_bytes(*id)),
        );
        Ok(EmailPage {
            state: QueryState::current(self.identity, QueryType::Email),
            position: query.position,
            has_more: rest.len() > ids.len(),
            ids,
            total: None,
        })
    }

    fn find(
        &mut self,
        query: &EmailQuery,
        term: &str,
        open: &mut BudgetVec<Id>,
    ) -> Result<Option<Emails>, snapshot::Error> {
        let mut list = Emails::new(self.budget).map_err(capacity)?;
        let mailbox = match query.scope {
            EmailScope::All => None,
            EmailScope::Mailbox(mailbox) => Some(mailbox),
            EmailScope::Empty => return Ok(Some(list)),
        };
        let Some(range) = Range::of(query.after, query.before) else {
            return Ok(Some(list));
        };
        if self.indexed(mailbox, range, term, &mut list)? == Extent::Cut {
            return Ok(None);
        }
        list.sort_unstable();
        list.dedup();
        // Some of these are in the index with a part of their text, and may be
        // in the list already.
        let mut rest = Emails::new(self.budget).map_err(capacity)?;
        self.unindexed(mailbox, range, &mut rest)?;
        let found = list.len();
        for email in rest {
            let found = list.get(..found).unwrap_or_default();
            if found.binary_search(&email).is_err() {
                open.try_push(email.1).map_err(capacity)?;
                list.try_push(email).map_err(capacity)?;
            }
        }
        open.sort_unstable();
        list.sort_unstable();
        if !query.ascending {
            // Emails of one time stay in the order of their ids.
            list.sort_unstable_by_key(|(time, id)| (std::cmp::Reverse(*time), *id));
        }
        Ok(Some(list))
    }

    /// The emails whose text the index has with `term` in it. Of too many
    /// texts it names only some, and then this lists nothing.
    fn indexed(
        &mut self,
        mailbox: Option<MailboxId>,
        range: Range,
        term: &str,
        list: &mut Emails,
    ) -> Result<Extent, snapshot::Error> {
        let account = self.identity.account;
        let args = [Value::Bytes(account.as_bytes()), VERSION, Value::Text(term)];
        let args = args.map(Arg::Value);
        let mut texts = 0usize;
        let extent = snapshot::page(self.db, "search_candidate_blobs", &args, |_| {
            texts += 1;
            Ok(())
        })?;
        if extent == Extent::Cut {
            return Ok(extent);
        }
        let last = self.last();
        // The same texts, each with its first emails.
        let most = Some((texts, TOGETHER));
        let names = ("search_candidates", "search_candidates_in");
        let rest = [
            VERSION,
            Value::Text(term),
            Value::Time(range.lower),
            Value::Time(range.upper),
        ];
        let mut held: BudgetVec<(Id, Id)> = BudgetVec::new(self.budget).map_err(capacity)?;
        let extent = self.matching(names, mailbox, &rest, most, |row| {
            let email = id(row, 1)?;
            listed_within(row, 3, last)?;
            held.try_push((id(row, 0)?, email)).map_err(capacity)?;
            list.try_push((time(row, 2)?, email)).map_err(capacity)
        })?;
        held.sort_unstable();
        for held in held.chunk_by(|(one, _), (other, _)| one == other) {
            let Some((blob, mut after)) = held.last().filter(|_| held.len() >= TOGETHER) else {
                continue;
            };
            loop {
                let names = ("search_blob_emails", "search_blob_emails_in");
                let rest = [
                    Value::Bytes(blob),
                    Value::Bytes(&after),
                    Value::Time(range.lower),
                    Value::Time(range.upper),
                ];
                let last = self.listed(names, mailbox, &rest, list)?;
                match last {
                    Some(last) => after = last,
                    None => break,
                }
            }
        }
        Ok(extent)
    }

    /// The emails whose whole text the index does not have.
    fn unindexed(
        &mut self,
        mailbox: Option<MailboxId>,
        range: Range,
        list: &mut Emails,
    ) -> Result<(), snapshot::Error> {
        let mut from = [0; 16];
        loop {
            let names = ("search_unprepared", "search_unprepared_in");
            let rest = [
                VERSION,
                Value::Bytes(&from),
                Value::Time(range.lower),
                Value::Time(range.upper),
            ];
            let last = self.listed(names, mailbox, &rest, list)?;
            match last.and_then(successor) {
                Some(next) => from = next,
                None => return Ok(()),
            }
        }
    }

    /// Add one page of emails, and return the last if there may be more.
    fn listed(
        &mut self,
        names: (&str, &str),
        mailbox: Option<MailboxId>,
        rest: &[Value<'_>],
        list: &mut Emails,
    ) -> Result<Option<Id>, snapshot::Error> {
        let known = self.last();
        let mut last = None;
        let extent = self.matching(names, mailbox, rest, None, |row| {
            listed_within(row, 2, known)?;
            let email = id(row, 0)?;
            last = Some(email);
            list.try_push((time(row, 1)?, email)).map_err(capacity)
        })?;
        Ok(last.filter(|_| extent == Extent::Cut))
    }

    /// Ask for the emails of the account, or of one of its folders, a page of
    /// them or at most as many as are known to be all.
    fn matching(
        &mut self,
        names: (&str, &str),
        mailbox: Option<MailboxId>,
        rest: &[Value<'_>],
        most: Option<(usize, usize)>,
        take: impl FnMut(Row<'_>) -> Result<(), snapshot::Error>,
    ) -> Result<Extent, snapshot::Error> {
        let account = self.identity.account;
        let mut args = [Arg::Value(Value::Null); 6];
        let values = std::iter::once(Value::Bytes(account.as_bytes()))
            .chain(mailbox.iter().map(|id| Value::Bytes(id.as_bytes())))
            .chain(rest.iter().copied());
        let mut used = 0;
        for (arg, value) in args.iter_mut().zip(values) {
            *arg = Arg::Value(value);
            used += 1;
        }
        let name = if mailbox.is_some() { names.1 } else { names.0 };
        let args = args.get(..used).ok_or(snapshot::Error::Integrity)?;
        match most {
            None => snapshot::page(self.db, name, args, take),
            Some(most) => known(self.db, name, args, most, take).map(|()| Extent::Whole),
        }
    }

    /// What the index says of an email's text, if it has the text of this
    /// body.
    fn text(&mut self, email: EmailId) -> Result<Option<Text>, Error> {
        let Some(stored) = self.stored(email)? else {
            return Ok(None);
        };
        if self.texts.is_none() {
            self.room(EMAILS)?;
            let texts = self.keep(Self::read_texts)?;
            self.texts = Some(texts);
        }
        let own = |text: &&Text| {
            text.blob == *stored.email.blob.as_bytes()
                && (text.length, text.digest) == (stored.row.length, stored.row.digest)
        };
        let mut texts = self.texts.iter().flatten().flatten();
        Ok(texts.find(own).copied())
    }

    /// The text the index keeps of an email, or none if it has none that
    /// serves.
    pub(crate) fn search_fields(
        &mut self,
        email: EmailId,
        work: &mut Meter,
        clock: &dyn Clock,
    ) -> Result<Option<SearchFields>, Error> {
        let Some(text) = self.text(email)? else {
            return Ok(None);
        };
        let mut part = Buffer::filled(self.budget, PART, 0u8).map_err(|_| Error::Capacity)?;
        let mut fields = BudgetVec::new(self.budget).map_err(|_| Error::Capacity)?;
        while fields.len() <= SearchFields::MAX_ENCODED {
            let start = fields.len() as u64;
            let count = self.keep(|view| {
                view.db
                    .blob_read(&text.fields, start, &mut part)
                    .map_err(snapshot::Error::Client)
            })?;
            let bytes = count as u64;
            spend(work, clock, 4 * bytes, 1 + bytes.div_ceil(4096))?;
            if count == 0 {
                break;
            }
            fields
                .try_extend_from_slice(part.get(..count).unwrap_or_default())
                .map_err(|_| Error::Capacity)?;
        }
        let found = search_index::digest(&text.digest, text.length, &fields, self.end)?;
        if found != text.expected {
            return Ok(None);
        }
        let charge = || spend(work, clock, 0, 1).map_err(SearchError::Storage);
        match SearchFields::decode_charged(&fields, charge) {
            // A row that contradicts its text serves for nothing.
            Ok(fields) => Ok(Some(fields).filter(|own| own.incomplete() == text.incomplete)),
            Err(SearchError::Storage(error)) => Err(error),
            Err(SearchError::StorageCapacity) => Err(Error::Capacity),
            Err(_) => Ok(None),
        }
    }

    /// The texts of the emails asked for last.
    fn read_texts(&mut self) -> Result<[Option<Text>; EMAILS], snapshot::Error> {
        let account = self.identity.account;
        let mut texts = [None; EMAILS];
        let mut keys = [Value::Null; EMAILS];
        let mut used = 0;
        for (key, stored) in keys.iter_mut().zip(self.emails.iter().flatten()) {
            *key = Value::Bytes(stored.email.blob.as_bytes());
            used += 1;
        }
        let args = [
            Arg::Value(Value::Bytes(account.as_bytes())),
            Arg::Array(keys.get(..used).ok_or(snapshot::Error::Integrity)?),
            Arg::Value(VERSION),
        ];
        let mut free = texts.iter_mut();
        known(self.db, "search_descriptors", &args, (used, 1), |row| {
            let (Some(Value::Bytes(sum)), Some(Value::Blob(fields)), Some(Value::Bytes(expected))) =
                (row.get(2), row.get(3), row.get(4))
            else {
                return Err(snapshot::Error::Integrity);
            };
            *free.next().ok_or(snapshot::Error::Integrity)? = Some(Text {
                blob: id(row, 0)?,
                length: uint(row, 1)?,
                digest: digest(sum)?,
                fields: *fields,
                expected: digest(expected)?,
                incomplete: flag(row, 5)?.ok_or(snapshot::Error::Integrity)?,
            });
            Ok(())
        })?;
        Ok(texts)
    }
}

fn spend(work: &mut Meter, clock: &dyn Clock, io_bytes: u64, records: u64) -> Result<(), Error> {
    let charge = Charge {
        io_bytes,
        records,
        ..Charge::default()
    };
    work.charge(clock.monotonic()?, charge)
        .map_err(|stop| match stop {
            Stop::Deadline => Error::Deadline,
            _ => Error::Capacity,
        })
}
