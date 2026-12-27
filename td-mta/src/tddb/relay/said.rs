//! What a smart host said about a message, until the store knows it. The
//! store may be away for longer than one turn waits for it, and nobody else
//! can say it: without this the message would go out a second time.
use super::{
    attempt::Broken,
    settle::{Attempt, Reached, Report},
    wire::Reply,
};
use crate::{ids::AccountId, ports::Error, tddb::change::Id};
use std::sync::{Mutex, MutexGuard, PoisonError};
use td_alloc::{push_in, reserve_vec, Budget};

pub(super) struct Said {
    pub(super) attempt: Attempt,
    /// To each recipient, by ordinal.
    pub(super) replies: Vec<(u32, Option<Reply>)>,
    /// To the message as a whole.
    pub(super) answer: Result<Reply, Broken>,
}

impl Said {
    pub(super) fn report(&self) -> Report<'_> {
        let (reached, route) = match &self.answer {
            Ok(answer) => (Reached::Answer(answer), None),
            Err(broken) => (
                Reached::Stopped {
                    reason: broken.reason,
                    ended: broken.ended,
                },
                broken.route,
            ),
        };
        Report {
            replies: &self.replies,
            reached,
            route,
        }
    }
}

/// What the relays of one process could not record yet, at most one for each
/// account: until it is recorded the account sends nothing else.
#[derive(Default)]
pub struct Unrecorded(Mutex<Vec<(AccountId, Said)>>);

impl Unrecorded {
    fn list(&self) -> MutexGuard<'_, Vec<(AccountId, Said)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Have room for one more before it is needed.
    pub(super) fn make_room(&self, budget: &Budget) -> Result<(), Error> {
        reserve_vec(budget, &mut self.list(), 1).map_err(|_| Error::Capacity)
    }

    pub(super) fn keep(&self, budget: &Budget, account: AccountId, said: Said) {
        let mut list = self.list();
        list.retain(|(other, _)| *other != account);
        // There is room, unless nothing was sent.
        let _ = push_in(budget, &mut list, (account, said));
    }

    /// What was said in `attempt` of `account`. What is there of an earlier
    /// attempt is of no more use.
    pub(super) fn take(&self, account: AccountId, attempt: &Id) -> Option<Said> {
        let mut list = self.list();
        let at = list.iter().position(|(other, _)| *other == account)?;
        let (_, said) = list.swap_remove(at);
        (said.attempt.id == *attempt).then_some(said)
    }
}
