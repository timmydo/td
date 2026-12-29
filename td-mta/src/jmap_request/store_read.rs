//! JMAP methods over the td-db store.
use super::{
    admit_body, email_get, email_search, mailbox_get::storage, object_changes, response, run_inner,
    Completed, DraftAccess, EmailOutput, Error, MailRead, Profile, ResponseRetention,
    SubmissionAccess,
};
use crate::{
    email_response::{EmailMetadata, EmailValues, Source, Stored},
    identity_catalog::Catalog,
    ids::{EmailId, MailboxId, SubmissionId, ThreadId},
    jmap_request::Mutation,
    ports,
    storage::{
        EmailPage, EmailQuery, Mailbox, Place, SubmissionMetadata, SubmissionPage, SubmissionQuery,
        MAX_BODY_BYTES,
    },
    store_fs::PinnedBlob,
    sync::{DataState, DataType},
    tddb::{change::Changes, view::View},
};

/// What is read behind the most that header fields may take, so that a message
/// with more of them is told from one that ends there.
const HEADER_REST: usize = 64 * 1024;

/// Run a batch that changes nothing. `execution` must not end before
/// `view` does.
pub(crate) fn run<'state, 'c, 's, 'sr, 'a>(
    plan: response::Plan<'state>,
    retention: ResponseRetention<'c, 's, 'sr, 'a>,
    execution: ports::Deadline,
    view: &mut View<'_, '_>,
    identities: Option<&Catalog>,
) -> Result<Completed<'state, 'c, 's, 'sr, 'a>, Error> {
    let account = view.identity().account;
    run_inner(
        plan,
        retention,
        execution,
        account,
        Profile {
            read: Some(view),
            identities,
            email_updates: true,
            ..Profile::default()
        },
    )
}

/// Run the one change that is the whole batch. `execution` must not end
/// before `changes` does.
pub(crate) fn run_set<'state, 'c, 's, 'sr, 'a>(
    plan: response::Plan<'state>,
    retention: ResponseRetention<'c, 's, 'sr, 'a>,
    execution: ports::Deadline,
    changes: &Changes<'_>,
) -> Result<Completed<'state, 'c, 's, 'sr, 'a>, Error> {
    let request = plan.request().map_err(|_| Error::State)?;
    let allowed = match request.mutation() {
        None => false,
        Some(Mutation::Send) => super::sends_one_draft(&request),
        Some(_) => true,
    };
    if !allowed {
        return Err(Error::InvalidArguments);
    }
    let submissions = changes.sending.map(|_| SubmissionAccess {
        creator: changes,
        canceler: Some(changes),
        filer: changes,
        clock: changes.clock,
        device: changes.device,
        state: changes.state(DataType::Submission),
    });
    run_inner(
        plan,
        retention,
        execution,
        changes.account,
        Profile {
            flags: Some((changes, changes.device)),
            mailboxes: Some((changes, changes.device)),
            drafts: Some(DraftAccess {
                creator: changes,
                device: changes.device,
                state: Some(changes.state(DataType::Email)),
            }),
            submissions,
            ..Profile::default()
        },
    )
}

impl Source for View<'_, '_> {
    type Error = ports::Error;
    fn check_snapshot(&mut self) -> Result<(), ports::Error> {
        View::check(self)
    }
    fn email_metadata(
        &mut self,
        email: EmailId,
        _scratch: &mut [u8],
    ) -> Result<Option<EmailMetadata>, ports::Error> {
        self.email(email)
    }
    fn email_mailboxes(
        &mut self,
        email: EmailId,
        after: Option<MailboxId>,
        maximum: usize,
    ) -> Result<EmailValues<MailboxId>, ports::Error> {
        let (values, has_more) = View::email_mailboxes(self, email, after, maximum)?;
        Ok(EmailValues {
            identity: View::identity(self),
            email,
            values,
            has_more,
        })
    }
    fn email_keywords(
        &mut self,
        email: EmailId,
        after: Option<&str>,
        maximum: usize,
    ) -> Result<EmailValues<String>, ports::Error> {
        let (values, has_more) = View::email_keywords(self, email, after, maximum)?;
        Ok(EmailValues {
            identity: View::identity(self),
            email,
            values,
            has_more,
        })
    }
    fn email_authentication(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        email: EmailId,
    ) -> Result<Option<crate::sender_authentication::Results>, ports::Error> {
        self.authentication(admission, email)
    }
}

impl MailRead for View<'_, '_> {
    fn prefetch_metadata(
        &mut self,
        _: &dyn td_alloc::Reservations,
        ids: &[EmailId],
        _: Stored,
    ) -> Result<(), Error> {
        self.prefetch(ids).map_err(storage)
    }
    fn search_room(&mut self) -> Result<(), Error> {
        View::search_room(self).map_err(storage)
    }
    fn search_email(
        &mut self,
        id: EmailId,
        limits: &crate::limits::Limits,
        search: &mut email_search::Search,
        clock: &dyn ports::Clock,
        work: &mut crate::admission::work::Meter,
    ) -> Result<bool, Error> {
        View::search_on(self).map_err(storage)?;
        // It was removed since the search began.
        if !self.prefetched(id) {
            return Ok(false);
        }
        if crate::search_index::compatible(limits) {
            if self.search_incomplete(id).map_err(storage)? {
                return Err(Error::MessageInterpretation);
            }
            if let Some(fields) = self.search_fields(id, work, clock).map_err(storage)? {
                return fields.matches_search(search, work, clock);
            }
        }
        let email = self.email(id).map_err(storage)?.ok_or(Error::State)?;
        search.reset();
        let mut own = self.reading(work, clock).map_err(storage)?;
        let given = own.remaining();
        let read = match email_search::charge_body(&mut own, clock, email.size) {
            Ok(()) => self
                .body(id, |pin| {
                    email_get::search_verified(pin, limits, search, clock, &mut own)
                })
                .map_err(storage)?
                .ok_or(Error::State)?,
            Err(error) => Err(error),
        };
        self.have_read(given, own.remaining());
        email_search::charge(work, clock, 1)?;
        let ended = own.stopped().is_some();
        let error = match read {
            Ok(read) => return Ok(read),
            Err(Error::StorageCapacity | Error::ExecutionDeadline) if ended => Error::MessageCost,
            Err(error) => error,
        };
        match error {
            // A message says what was found in it before its reading ended.
            Error::MessageInterpretation | Error::MessageCost if search.matched() => Ok(true),
            error => Err(error),
        }
    }
    fn identity(&self) -> ports::ViewIdentity {
        View::identity(self)
    }
    fn moved(&mut self) -> bool {
        View::moved(self)
    }
    fn check(&mut self) -> Result<(), Error> {
        View::check(self).map_err(storage)
    }
    fn mailboxes(&mut self) -> Result<Vec<Mailbox>, Error> {
        View::mailboxes(self).map_err(storage)
    }
    fn query(&mut self, query: EmailQuery) -> Result<EmailPage, Error> {
        View::query(self, query).map_err(storage)
    }
    fn searching(&self) -> std::time::Duration {
        View::searching(self)
    }
    fn place(&self, id: EmailId) -> Option<Place> {
        View::place(self, id)
    }
    fn search_candidates(
        &mut self,
        query: EmailQuery,
        term: Option<&str>,
        behind: Option<Place>,
    ) -> Result<EmailPage, Error> {
        View::search_behind(self, query, term, behind).map_err(storage)
    }
    fn query_submissions(&mut self, query: SubmissionQuery) -> Result<SubmissionPage, Error> {
        View::query_submissions(self, query).map_err(storage)
    }
    fn submission(&mut self, id: SubmissionId) -> Result<Option<SubmissionMetadata>, Error> {
        View::submission(self, id).map_err(storage)
    }
    fn changes(
        &mut self,
        kind: DataType,
        since: DataState,
        maximum: usize,
        before_poll: &mut dyn FnMut() -> Result<(), ports::Error>,
    ) -> Result<crate::jmap_changes::Page, Error> {
        View::changes(self, kind, since, maximum, before_poll).map_err(object_changes::changes)
    }
    fn thread_emails(
        &mut self,
        thread: ThreadId,
        after: Option<ports::ThreadEmail>,
        maximum: usize,
    ) -> Result<Option<ports::ThreadEmails>, Error> {
        View::thread_emails(self, thread, after, maximum).map_err(storage)
    }
    fn email_body(
        &mut self,
        email: EmailId,
        mut projection: email_get::BodyProjection<'_>,
        output: &mut dyn EmailOutput,
    ) -> Result<(), Error> {
        self.fresh().map_err(storage)?;
        if self.email(email).map_err(storage)? != Some(projection.metadata) {
            return Err(Error::State);
        }
        let size = projection.metadata.size;
        if size > MAX_BODY_BYTES {
            return Err(Error::StorageCapacity);
        }
        // More than what the header fields may take, to tell when they do.
        let header = projection.limits.header_bytes.saturating_add(HEADER_REST);
        let whole = projection.selection.body();
        let length = if whole { size } else { size.min(header as u64) };
        admit_body(length, &mut projection, output)?;
        let write = |pin: &mut PinnedBlob<'_, '_>| {
            email_get::write_verified(
                output,
                pin,
                projection.limits,
                (projection.selection, projection.options),
                projection.clock,
                projection.work,
            )
        };
        let written = if whole {
            self.body(email, write)
        } else {
            self.beginning(email, header, write)
        };
        written.map_err(storage)?.ok_or(Error::State)?
    }
}
