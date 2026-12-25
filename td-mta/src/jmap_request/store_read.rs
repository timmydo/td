//! JMAP methods over the td-db store. Searching text and submissions are not
//! served from it yet.
use super::{
    admit_body, email_get, mailbox_get::storage, object_changes, response, run_inner, Completed,
    EmailOutput, Error, MailRead, Profile, ResponseRetention,
};
use crate::{
    email_response::{EmailMetadata, EmailValues, Source, Stored},
    ids::{EmailId, MailboxId, SubmissionId, ThreadId},
    jmap_request::Mutation,
    ports,
    storage::{body::MAX_BODY_BYTES, mailboxes::Mailbox, read},
    sync::{DataState, DataType},
    tddb::{change::Changes, view::View},
};

/// Run a batch that changes nothing. `execution` must not end before
/// `view` does.
pub(crate) fn run<'state, 'c, 's, 'sr, 'a>(
    plan: response::Plan<'state>,
    retention: ResponseRetention<'c, 's, 'sr, 'a>,
    execution: ports::Deadline,
    view: &mut View<'_, '_>,
) -> Result<Completed<'state, 'c, 's, 'sr, 'a>, Error> {
    let account = view.identity().account;
    run_inner(
        plan,
        retention,
        execution,
        account,
        Profile {
            read: Some(view),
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
    if !matches!(
        request.mutation(),
        Some(Mutation::Email | Mutation::Mailbox)
    ) {
        return Err(Error::InvalidArguments);
    }
    run_inner(
        plan,
        retention,
        execution,
        changes.account,
        Profile {
            flags: Some((changes, changes.device)),
            mailboxes: Some((changes, changes.device)),
            ..Profile::default()
        },
    )
}

impl Source for View<'_, '_> {
    type Error = read::Error;
    fn check_snapshot(&mut self) -> Result<(), read::Error> {
        Ok(View::check(self)?)
    }
    fn email_metadata(
        &mut self,
        email: EmailId,
        _scratch: &mut [u8],
    ) -> Result<Option<EmailMetadata>, read::Error> {
        Ok(self.email(email)?)
    }
    fn email_mailboxes(
        &mut self,
        email: EmailId,
        after: Option<MailboxId>,
        maximum: usize,
    ) -> Result<EmailValues<MailboxId>, read::Error> {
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
    ) -> Result<EmailValues<String>, read::Error> {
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
    ) -> Result<Option<crate::sender_authentication::Results>, read::Error> {
        Ok(self.authentication(admission, email)?)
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
    fn search_email(
        &mut self,
        _: EmailId,
        _: &crate::limits::Limits,
        _: &mut super::email_search::Search,
        _: &dyn ports::Clock,
        _: &mut crate::admission::work::Meter,
    ) -> Result<bool, Error> {
        Err(Error::UnsupportedFilter)
    }
    fn identity(&self) -> ports::ViewIdentity {
        View::identity(self)
    }
    fn check(&mut self) -> Result<(), Error> {
        View::check(self).map_err(storage)
    }
    fn mailboxes(&mut self) -> Result<Vec<Mailbox>, Error> {
        View::mailboxes(self).map_err(storage)
    }
    fn query(&mut self, query: read::EmailQuery) -> Result<read::EmailPage, Error> {
        View::query(self, query).map_err(storage)
    }
    fn search_candidates(
        &mut self,
        _: read::EmailQuery,
        _: Option<&str>,
    ) -> Result<read::EmailPage, Error> {
        Err(Error::UnsupportedFilter)
    }
    fn query_submissions(
        &mut self,
        _: read::SubmissionQuery,
    ) -> Result<read::SubmissionPage, Error> {
        Err(Error::UnknownMethod)
    }
    fn submission(&mut self, _: SubmissionId) -> Result<Option<read::SubmissionMetadata>, Error> {
        Err(Error::UnknownMethod)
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
        if self.email(email).map_err(storage)? != Some(projection.metadata) {
            return Err(Error::State);
        }
        if projection.metadata.size > MAX_BODY_BYTES {
            return Err(Error::StorageCapacity);
        }
        admit_body(projection.metadata.size, &mut projection, output)?;
        self.body(email, |pin| {
            email_get::write_verified(
                output,
                pin,
                projection.limits,
                (projection.selection, projection.options),
                projection.clock,
                projection.work,
            )
        })
        .map_err(storage)?
        .ok_or(Error::State)?
    }
}
