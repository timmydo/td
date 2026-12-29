//! td-mail inbox paging over one retained snapshot and bounded external sort.
use super::{
    push::{Children, Name},
    Error, Worker,
};
use crate::{
    admission::work::{Charge, Meter},
    ids::{EmailId, MailboxId},
    ports::{Clock, Tick},
    storage::Place,
    sync::{QueryState, QueryType},
    wire,
};
use std::{ops::Range, time::Duration};
use td_json::scan;
/// What a search found for one page.
struct Searched {
    page: crate::storage::EmailPage,
    /// The messages it could not look through.
    skipped: u64,
    /// Where the page ends, if there may be more behind it.
    next: Option<Place>,
}

/// How far a search looks on for what its answer need not have: for a time,
/// or half of the time the request has left if that is less, and with half of
/// the work the method may do. What is left is for the message it is at then
/// and for the other methods of the request.
struct Step {
    end: Tick,
    least: Charge,
}
impl Step {
    fn begin(work: &Meter, clock: &dyn Clock, most: Duration) -> Result<Self, Error> {
        let now = clock.monotonic().map_err(Error::Storage)?;
        let half = work.deadline().tick().0.saturating_sub(now.0) / 2;
        let most = u64::try_from(most.as_millis()).unwrap_or(u64::MAX);
        let left = work.remaining();
        Ok(Self {
            end: Tick(now.0.saturating_add(half.min(most))),
            least: Charge {
                io_bytes: left.io_bytes / 2,
                records: left.records / 2,
                ..Charge::default()
            },
        })
    }
    fn over(&self, work: &Meter, clock: &dyn Clock) -> Result<bool, Error> {
        let left = work.remaining();
        Ok(clock.monotonic().map_err(Error::Storage)? >= self.end
            || left.io_bytes < self.least.io_bytes
            || left.records < self.least.records)
    }
}

/// A place as a client gives it back.
fn place_text(time: i64, email: EmailId) -> Result<[u8; 48], Error> {
    let mut text = [0; 48];
    let (digits, id) = text.split_at_mut(16);
    wire::hex(&time.to_be_bytes(), digits).map_err(|_| Error::State)?;
    wire::hex(email.as_bytes(), id).map_err(|_| Error::State)?;
    Ok(text)
}
fn place(text: &[u8]) -> Result<Place, Error> {
    let (time, id) = text.split_at_checked(16).ok_or(Error::InvalidArguments)?;
    let time = wire::unhex(time).map_err(|_| Error::InvalidArguments)?;
    let id = wire::unhex(id).map_err(|_| Error::InvalidArguments)?;
    Ok((i64::from_be_bytes(time), EmailId::from_bytes(id)))
}

#[derive(Default)]
struct Filter {
    mailbox: Option<Option<MailboxId>>,
    after: Option<i64>,
    before: Option<i64>,
    search: Option<super::email_search::Search>,
}
impl Worker<'_, '_, '_, '_, '_> {
    fn email_filter(&mut self, range: Range<u64>, result: &mut Filter) -> Result<(), Error> {
        let mut fields = Children::new(range.clone(), scan::Kind::Object)?;
        let (mut operator, mut conditions, mut scalar) = (false, None, false);
        while let Some(item) = fields.next(self)? {
            match item.key.bytes() {
                b"operator" => {
                    if self.read.is_none() || self.push_string(&item)?.bytes() != b"AND" {
                        return Err(Error::UnsupportedFilter);
                    }
                    operator = true;
                }
                b"conditions" if self.read.is_none() => return Err(Error::UnsupportedFilter),
                b"conditions" => conditions = Some(item),
                _ => scalar = true,
            }
        }
        match (operator, conditions) {
            (false, None) => self.email_condition(range, result),
            (true, Some(conditions)) if !scalar => {
                let mut conditions = Children::new(conditions.range, scan::Kind::Array)?;
                while let Some(item) = conditions.next(self)? {
                    self.email_condition(item.range, result)?;
                }
                Ok(())
            }
            _ => Err(Error::InvalidArguments),
        }
    }
    fn email_condition(&mut self, range: Range<u64>, result: &mut Filter) -> Result<(), Error> {
        let mut fields = Children::new(range, scan::Kind::Object)?;
        while let Some(item) = fields.next(self)? {
            match item.key.bytes() {
                b"text" if result.search.is_none() => {
                    result.search = Some(self.search_operand(&item)?)
                }
                b"minSize" => {
                    let size = self.query_integer(&item)?;
                    if size < 0 {
                        return Err(Error::InvalidArguments);
                    }
                    if size != 0 {
                        return Err(Error::UnsupportedFilter);
                    }
                }
                b"inMailbox" => {
                    let mailbox = self.push_string(&item)?.wire_id()?.local();
                    result.mailbox = Some(match result.mailbox {
                        None => mailbox,
                        Some(previous) if previous == mailbox => mailbox,
                        Some(None) => None,
                        Some(Some(_)) if mailbox.is_none() => None,
                        Some(Some(_)) => return Err(Error::UnsupportedFilter),
                    });
                }
                b"after" | b"before" if self.read.is_some() => {
                    let date = super::query_date::parse(self.push_string(&item)?.bytes())?;
                    if item.key.bytes() == b"after" {
                        result.after = Some(result.after.map_or(date, |old| old.max(date)));
                    } else {
                        result.before = Some(result.before.map_or(date, |old| old.min(date)));
                    }
                }
                _ => return Err(Error::UnsupportedFilter),
            }
        }
        Ok(())
    }
}
struct Arguments {
    account: Name,
    mailbox: Option<Option<MailboxId>>,
    after: Option<i64>,
    before: Option<i64>,
    ascending: bool,
    position: u64,
    limit: usize,
    include_limit: bool,
    total: bool,
    search: Option<super::email_search::Search>,
    /// Where the client's last step ended.
    from: Option<Place>,
}
impl Worker<'_, '_, '_, '_, '_> {
    fn email_query_arguments(
        &mut self,
        range: Range<u64>,
        page: usize,
    ) -> Result<Arguments, Error> {
        let mut fields = Children::new(range, scan::Kind::Object)?;
        let mut account = None;
        let mut filter = Filter::default();
        let (mut ascending, mut total) = (false, false);
        let mut from = None;
        let (mut position, mut limit, mut include_limit) = (0, page, true);
        while let Some(item) = fields.next(self)? {
            match item.key.bytes() {
                b"accountId" => account = Some(self.push_string(&item)?),
                b"filter" if item.kind == scan::Kind::Null => (),
                b"filter" => self.email_filter(item.range, &mut filter)?,
                b"sort" if item.kind == scan::Kind::Null => (),
                b"sort" => {
                    let mut sort = Children::new(item.range, scan::Kind::Array)?;
                    if let Some(item) = sort.next(self)? {
                        let mut comparator = Children::new(item.range, scan::Kind::Object)?;
                        let mut property = false;
                        ascending = true;
                        while let Some(item) = comparator.next(self)? {
                            match item.key.bytes() {
                                b"property" => {
                                    if self
                                        .push_string(&item)
                                        .map_err(|error| {
                                            if error == Error::InvalidArguments
                                                && item.kind == scan::Kind::String
                                            {
                                                Error::UnsupportedSort
                                            } else {
                                                error
                                            }
                                        })?
                                        .bytes()
                                        != b"receivedAt"
                                    {
                                        return Err(Error::UnsupportedSort);
                                    }
                                    property = true;
                                }
                                b"isAscending" => ascending = self.query_boolean(&item)?,
                                b"collation" if item.kind == scan::Kind::Null => (),
                                b"collation" if item.kind == scan::Kind::String => (),
                                b"collation" => return Err(Error::InvalidArguments),
                                _ => return Err(Error::InvalidArguments),
                            }
                        }
                        if !property {
                            return Err(Error::InvalidArguments);
                        }
                        if sort.next(self)?.is_some() {
                            return Err(Error::UnsupportedSort);
                        }
                    }
                }
                b"collapseThreads" => {
                    if self.query_boolean(&item)? {
                        return Err(Error::InvalidArguments);
                    }
                }
                b"calculateTotal" => total = self.query_boolean(&item)?,
                b"searchFrom" if !self.search_steps => return Err(Error::InvalidArguments),
                b"searchFrom" if item.kind == scan::Kind::Null => (),
                b"searchFrom" => from = Some(place(self.push_string(&item)?.bytes())?),
                b"position" => {
                    position = u64::try_from(self.query_integer(&item)?)
                        .map_err(|_| Error::InvalidArguments)?
                }
                b"limit" if item.kind == scan::Kind::Null => (),
                b"limit" => {
                    let requested = u64::try_from(self.query_integer(&item)?)
                        .map_err(|_| Error::InvalidArguments)?;
                    limit = page.min(usize::try_from(requested).unwrap_or(usize::MAX));
                    include_limit = requested > page as u64;
                }
                _ => return Err(Error::InvalidArguments),
            }
        }
        let account = account.ok_or(Error::InvalidArguments)?;
        if account.wire_id()?.local() != Some(self.account) {
            return Err(Error::AccountNotFound);
        }
        if let Some((time, _)) = from {
            // Of an answer to this same search.
            let within = filter.after.is_none_or(|after| after <= time)
                && filter.before.is_none_or(|before| time < before);
            if filter.search.is_none() || !within {
                return Err(Error::InvalidArguments);
            }
        }
        Ok(Arguments {
            account,
            mailbox: filter.mailbox,
            after: filter.after,
            before: filter.before,
            ascending,
            position,
            limit,
            include_limit,
            total,
            search: filter.search,
            from,
        })
    }
}
impl Worker<'_, '_, '_, '_, '_> {
    fn search_page(
        &mut self,
        view: &mut dyn super::MailRead,
        mut query: crate::storage::EmailQuery,
        search: &mut super::email_search::Search,
        limits: &crate::limits::Limits,
        behind: Option<Place>,
    ) -> Result<Searched, Error> {
        use crate::storage::EmailPage;
        let mut timer = crate::performance::Timer::start(crate::performance::Phase::JmapSearch);
        if search.matched() {
            let page = match behind {
                Some(_) => EmailPage {
                    position: query.position,
                    ..view.search_candidates(
                        crate::storage::EmailQuery {
                            position: 0,
                            calculate_total: false,
                            ..query
                        },
                        None,
                        behind,
                    )?
                },
                None => view.query(query)?,
            };
            let mut next = None;
            if let (true, true, Some(&id)) = (self.search_steps, page.has_more, page.ids.last()) {
                let stored = crate::email_response::Stored::id_only();
                view.prefetch_metadata(self.budget, &[id], stored)?;
                // Without it the client would take this page for the last.
                next = Some(view.place(id).ok_or(Error::State)?);
            }
            timer.succeeded();
            return Ok(Searched {
                page,
                skipped: 0,
                next,
            });
        }
        let (clock, mut work) = self
            .retention
            .method_body_context(self.execution)
            .map_err(Error::Storage)?;
        let mut result = EmailPage {
            state: QueryState::current(view.identity(), QueryType::Email),
            position: query.position,
            ids: Vec::new(),
            total: None,
            has_more: false,
        };
        result
            .ids
            .try_reserve_exact(query.limit)
            .map_err(|_| Error::StorageCapacity)?;
        let term = if crate::search_index::compatible(limits) {
            search.candidate_term()?
        } else {
            None
        };
        let batch = 256;
        // The client says how many matches come before a place, so they are not
        // looked at again, nor what was skipped there: nothing then to count.
        query.calculate_total &= behind.is_none();
        let mut matches = behind.map_or(0, |_| query.position);
        let (mut offset, mut skipped) = (0u64, 0u64);
        let (mut step, mut counted) = (None, true);
        // Where the page ends, if it may not be the last.
        let mut next = None;
        'pages: while query.calculate_total || result.ids.len() < query.limit {
            self.check()?;
            super::email_search::charge(&mut work, clock.as_ref(), batch as u64)?;
            let page = view.search_candidates(
                crate::storage::EmailQuery {
                    position: offset,
                    limit: batch,
                    calculate_total: false,
                    ..query
                },
                term.as_deref(),
                behind,
            )?;
            if page.position != offset || page.ids.len() > batch {
                return Err(Error::State);
            }
            offset = offset
                .checked_add(page.ids.len() as u64)
                .ok_or(Error::StorageCapacity)?;
            if step.is_none() {
                // What every step begins with takes no time of it.
                step = Some(Step::begin(&work, clock.as_ref(), view.searching())?);
            }
            let step = step.as_ref().ok_or(Error::State)?;
            for window in page.ids.chunks(crate::storage::MAX_METADATA_IDS) {
                view.search_room()?;
                view.prefetch_metadata(
                    self.budget,
                    window,
                    crate::email_response::Stored::id_only(),
                )?;
                for &id in window {
                    self.check()?;
                    let full = result.ids.len() == query.limit;
                    let last = !page.has_more && page.ids.last() == Some(&id);
                    let found = view.search_email(id, limits, search, clock.as_ref(), &mut work);
                    let matched = match found {
                        Ok(matched) => matched,
                        // The page is there, and only the total is not to be had.
                        // What is behind the page is for the next to skip.
                        Err(Error::MessageInterpretation | Error::MessageCost)
                            if full && (query.limit > 0 || !self.partial_search) =>
                        {
                            counted = false;
                            break 'pages;
                        }
                        Err(Error::MessageInterpretation | Error::MessageCost)
                            if self.partial_search =>
                        {
                            skipped = skipped.checked_add(1).ok_or(Error::StorageCapacity)?;
                            false
                        }
                        Err(error) => return Err(error),
                    };
                    if matched {
                        if matches >= query.position && result.ids.len() < query.limit {
                            result.ids.push(id);
                            if result.ids.len() == query.limit {
                                next = view.place(id).filter(|_| !last);
                            }
                        }
                        matches = matches.checked_add(1).ok_or(Error::StorageCapacity)?;
                        // Where one was skipped there is no total to look on for.
                        let total = query.calculate_total && skipped == 0;
                        if !total && result.ids.len() == query.limit && query.limit > 0 {
                            counted = false;
                            break 'pages;
                        }
                    }
                    let full = result.ids.len() == query.limit;
                    let enough = full || (self.search_steps && matches >= query.position);
                    if enough && !last && step.over(&work, clock.as_ref())? {
                        if !full {
                            // One removed meanwhile has no place any more.
                            let Some(place) = view.place(id) else {
                                continue;
                            };
                            next = Some(place);
                        }
                        counted = false;
                        break 'pages;
                    }
                }
            }
            if !page.has_more {
                break;
            }
        }
        if query.calculate_total
            && counted
            && matches <= query.position.saturating_add(query.limit as u64)
        {
            next = None;
        }
        if query.calculate_total && counted && skipped == 0 {
            result.total = Some(matches);
        }
        view.check()?;
        super::email_search::charge(&mut work, clock.as_ref(), 0)?;
        timer.succeeded();
        Ok(Searched {
            page: result,
            skipped,
            next: next.filter(|_| self.search_steps),
        })
    }

    pub(super) fn email_query(
        &mut self,
        range: Range<u64>,
        page: usize,
        limits: &crate::limits::Limits,
    ) -> Result<Range<u64>, Error> {
        let arguments = self.email_query_arguments(range, page)?;
        if let Some(view) = self.read.take() {
            let result = self.query_page(view, arguments, limits);
            self.read = Some(view);
            return result;
        }
        Err(Error::Storage(crate::ports::Error::Invalid))
    }

    fn query_page(
        &mut self,
        view: &mut dyn super::MailRead,
        arguments: Arguments,
        limits: &crate::limits::Limits,
    ) -> Result<Range<u64>, Error> {
        use crate::storage::{EmailQuery, EmailScope};
        self.check()?;
        let query = EmailQuery {
            scope: match arguments.mailbox {
                None => EmailScope::All,
                Some(Some(mailbox)) => EmailScope::Mailbox(mailbox),
                Some(None) => EmailScope::Empty,
            },
            after: arguments.after,
            before: arguments.before,
            ascending: arguments.ascending,
            position: arguments.position,
            limit: arguments.limit,
            calculate_total: arguments.total,
        };
        let searched = arguments.search.is_some();
        let Searched {
            page: result,
            skipped,
            next,
        } = if let Some(mut search) = arguments.search {
            self.search_page(view, query, &mut search, limits, arguments.from)?
        } else {
            Searched {
                page: view.query(query)?,
                skipped: 0,
                next: None,
            }
        };
        let state = result.state;
        if result.position != arguments.position
            || result.ids.len() > arguments.limit
            || (result.total.is_some() && !arguments.total)
            || (result.total.is_none() && arguments.total && !searched)
        {
            return Err(Error::State);
        }
        let start = self.retention.len();
        self.append(br#"{"accountId":"#)?;
        self.push_id(&arguments.account)?;
        self.append(br#","queryState":""#)?;
        self.append(
            state
                .encode(&mut [0; QueryState::WIRE_BYTES])
                .map_err(|_| Error::State)?
                .as_bytes(),
        )?;
        self.append(br#"","canCalculateChanges":false,"position":"#)?;
        self.append(result.position.to_string().as_bytes())?;
        if arguments.include_limit {
            self.append(br#","limit":"#)?;
            self.append(arguments.limit.to_string().as_bytes())?;
        }
        if let Some(total) = result.total {
            self.append(br#","total":"#)?;
            self.append(total.to_string().as_bytes())?;
        }
        if self.partial_search {
            self.append(br#","searchSkipped":"#)?;
            self.append(skipped.to_string().as_bytes())?;
        }
        let ids: &[u8] = br#","ids":["#;
        let mut parts = [ids, b"", b"", b""];
        let place;
        if let Some((time, email)) = next {
            place = place_text(time, email)?;
            parts = [br#","searchNext":""#, &place, b"\"", ids];
        }
        for part in parts {
            self.append(part)?;
        }
        let mut first = true;
        for id in result.ids {
            self.check()?;
            if !first {
                self.append(b",")?;
            }
            first = false;
            self.append(b"\"")?;
            self.append(
                wire::encode_id(id, &mut [0; wire::IdKind::WIRE_BYTES])
                    .map_err(|_| Error::State)?
                    .as_bytes(),
            )?;
            self.append(b"\"")?;
        }
        self.append(b"]}")?;
        view.check()?;
        self.check()?;
        let end = self.retention.publish().map_err(Error::Storage)?;
        Ok(start..end)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ports::{Deadline, Time};
    use std::sync::atomic::{AtomicU64, Ordering};
    struct At(AtomicU64);
    impl Clock for At {
        fn sample(&self) -> Result<Time, crate::ports::Error> {
            Ok(Time {
                utc_ms: 0,
                monotonic: Tick(self.0.load(Ordering::Relaxed)),
            })
        }
    }
    const ALL: Charge = Charge {
        io_bytes: 100,
        records: 10,
        output_bytes: 0,
        unlinks: 0,
    };

    #[test]
    fn a_step_ends_at_its_time_or_at_half_of_what_the_request_has_left() {
        let most = Duration::from_millis(50);
        for (left, length) in [(1000, 50), (100, 50), (99, 49), (10, 5), (0, 0)] {
            let clock = At(1000.into());
            let work = Meter::new(Deadline::after(Tick(0), 1000 + left).unwrap(), ALL);
            let step = Step::begin(&work, &clock, most).unwrap();
            if length > 0 {
                clock.0.store(1000 + length - 1, Ordering::Relaxed);
                assert_eq!(step.over(&work, &clock), Ok(false), "{left}");
            }
            clock.0.store(1000 + length, Ordering::Relaxed);
            assert_eq!(step.over(&work, &clock), Ok(true), "{left}");
        }
    }

    #[test]
    fn a_step_leaves_half_of_the_work_there_is() {
        let clock = At(0.into());
        for (io_bytes, records, over) in [(50, 5, false), (51, 0, true), (0, 6, true)] {
            let mut work = Meter::new(Deadline::after(Tick(0), 1000).unwrap(), ALL);
            let step = Step::begin(&work, &clock, Duration::from_millis(50)).unwrap();
            let charge = Charge {
                io_bytes,
                records,
                ..Charge::default()
            };
            work.charge(Tick(0), charge).unwrap();
            assert_eq!(step.over(&work, &clock), Ok(over));
        }
    }

    #[test]
    fn a_place_comes_back_as_it_was() {
        for time in [i64::MIN, -1, 0, 1_767_000_000_000, i64::MAX] {
            let there = (time, EmailId::from_bytes([0xa5; 16]));
            let text = place_text(there.0, there.1).unwrap();
            assert_eq!(place(&text), Ok(there));
            assert_eq!(place(&text[1..]), Err(Error::InvalidArguments));
        }
    }
}
