//! What an account has sent, by identity and time.
use super::{
    super::service::{id, sequence_within},
    time, List, Range, View,
};
use crate::{
    ids::{EmailId, IdentityId, SubmissionId, ThreadId},
    ports::Error,
    storage::read::{SubmissionMetadata, SubmissionPage, SubmissionQuery, MAX_SUBMISSION_PAGE},
    sync::{QueryState, QueryType},
};
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::snapshot::{self, singleton};

impl List {
    fn sent(identity: IdentityId) -> Self {
        Self {
            ascending: "submission_page_asc",
            descending: "submission_page_desc",
            tie: "submission_page_desc_tie",
            within: Some(*identity.as_bytes()),
        }
    }
}

impl View<'_, '_> {
    /// What was submitted, even if the message sent has been removed since.
    pub(crate) fn submission(
        &mut self,
        submission: SubmissionId,
    ) -> Result<Option<SubmissionMetadata>, Error> {
        self.fresh()?;
        let (identity, last) = (self.identity, self.last());
        let args = [identity.account.as_bytes(), submission.as_bytes()];
        let args = args.map(|id| Arg::Value(Value::Bytes(id)));
        self.keep(|view| {
            singleton(view.db, "submission_row", &args, |row| {
                sequence_within(row, 4, last)?;
                Ok(SubmissionMetadata {
                    view: identity,
                    submission,
                    email: EmailId::from_bytes(id(row, 0)?),
                    thread: ThreadId::from_bytes(id(row, 1)?),
                    identity: IdentityId::from_bytes(id(row, 2)?),
                    send_at: time(row, 3)?,
                })
            })
        })
    }

    /// Submissions of one identity by the time they were made, those of one
    /// time by id.
    pub(crate) fn query_submissions(
        &mut self,
        query: SubmissionQuery,
    ) -> Result<SubmissionPage, Error> {
        self.fresh()?;
        self.keep(|view| view.read_submissions(query))
    }

    fn read_submissions(
        &mut self,
        query: SubmissionQuery,
    ) -> Result<SubmissionPage, snapshot::Error> {
        if query.limit > MAX_SUBMISSION_PAGE {
            return Err(snapshot::Error::Capacity);
        }
        let mut page = SubmissionPage {
            state: QueryState::current(self.identity, QueryType::Submission),
            position: query.position,
            ids: Vec::new(),
            total: query.calculate_total.then_some(0),
            has_more: false,
        };
        let Some(range) = Range::of(Some(query.after), Some(query.before)) else {
            return Ok(page);
        };
        let list = List::sent(query.identity);
        if let Some(total) = &mut page.total {
            self.ascending(&list, range, None, |_| {
                *total += 1;
                true
            })?;
        }
        let order = (query.ascending, query.position, query.limit);
        let (entries, more) = self.window(&list, range, order, None)?;
        page.ids = self.ids(&entries, SubmissionId::from_bytes)?;
        page.has_more = more;
        Ok(page)
    }
}
