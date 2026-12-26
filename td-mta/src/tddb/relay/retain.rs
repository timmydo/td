//! Removing what an account has kept for long enough: messages that were
//! sent, the attempts to send them, and uploads no message uses.
use super::{Now, Relay, Step, Turn, Worker};
use crate::{
    ports::Error,
    queue_retention::RETENTION_MS,
    tddb::{
        change::{Calls, Id, Plan},
        service::{capacity, id},
        view::{successor, time},
        RoleSocket,
    },
};
use td_alloc::Budget;
use td_db_client::wire::Arg;
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, Extent},
    write::Writer,
};

/// How long attempts_reclaim keeps an attempt.
const ATTEMPT_MS: i64 = 3_600_000;
/// The most attempts, and the most uploads, one call removes.
const ATTEMPTS: usize = 64;
const UPLOADS: usize = 16;

/// What one change removes.
enum Old<'r> {
    /// Those of `route`, which is held, need not be old.
    Attempts {
        route: &'r str,
        ids: Vec<Id>,
    },
    Uploads(Vec<Id>),
    /// A message that is no longer under way, its body and its attempts.
    Submission {
        id: Id,
        blob: Id,
        attempts: Vec<Id>,
    },
    Nothing,
}

impl Step for Old<'_> {}
impl Plan for Old<'_> {
    fn calls<'a>(&'a self, calls: &mut Calls<'a>) -> Result<(), Error> {
        let list =
            |calls: &mut Calls<'a>, ids: &'a [Id]| ids.iter().try_for_each(|id| calls.id(id));
        match self {
            Self::Nothing => Ok(()),
            Self::Attempts { route, ids } => {
                list(calls, ids)?;
                calls.add_unnumbered("attempts_reclaim", &[Value::Text(route)])
            }
            Self::Uploads(ids) => {
                list(calls, ids)?;
                calls.add_unnumbered("lease_reclaim", &[])
            }
            Self::Submission { id, blob, attempts } => {
                list(calls, attempts)?;
                calls.add_ids("attempts_retire", None)?;
                calls.add("submission_retire", &[Value::Bytes(id), Value::Uint(0)])?;
                calls.id(blob)?;
                calls.add("blobs_retire", &[])
            }
        }
    }
}

impl Relay<'_> {
    /// Remove some of what the account need not keep any longer.
    /// [`Turn::Done`] says that there may be more.
    pub fn retain(&self) -> Result<Turn, Error> {
        let mut worker = Worker::new(self)?;
        let budget = self.service.budget;
        let at = worker.read(|_, now| Ok(now.at))?;
        self.status(at)?;
        // An unproven clock may be fast, so it removes nothing.
        let Some(cutoff) = self
            .guard
            .lock()
            .map_err(|_| Error::Invalid)?
            .retention_time()
        else {
            return Ok(Turn::Idle);
        };
        let cutoff = cutoff.cutoff;
        let old = |db: &mut Writer<'_, RoleSocket>, now: &Now| {
            oldest(db, self, budget, now.at.min(cutoff))
        };
        if matches!(worker.read(|db, now| old(db, &now))?, Old::Nothing) {
            return Ok(Turn::Idle);
        }
        if !worker.claim()? {
            return Ok(Turn::Busy);
        }
        let done = worker.commit(None, old).map_err(Error::from);
        worker.release();
        Ok(match done? {
            Old::Nothing => Turn::Idle,
            _ => Turn::Done,
        })
    }
}

fn oldest<'r>(
    db: &mut Writer<'_, RoleSocket>,
    relay: &Relay<'r>,
    budget: &Budget,
    at: i64,
) -> Result<Old<'r>, snapshot::Error> {
    let account = Arg::Value(Value::Bytes(relay.account.as_bytes()));
    let mut list = |name: &str, args: &[Arg<'_>], most: usize| {
        let mut ids = Vec::new();
        // A later turn removes what this one leaves.
        let _ = snapshot::page(db, name, args, |row| {
            if ids.len() == most {
                return Ok(());
            }
            td_alloc::push_in(budget, &mut ids, id(row, 0)?).map_err(capacity)
        })?;
        Ok::<_, snapshot::Error>(ids)
    };
    let before = Value::Time(at.saturating_sub(ATTEMPT_MS));
    let attempts = list(
        "reclaim_candidates",
        &[
            account,
            Arg::Value(Value::Text(relay.route)),
            Arg::Value(before),
        ],
        ATTEMPTS,
    )?;
    if !attempts.is_empty() {
        return Ok(Old::Attempts {
            route: relay.route,
            ids: attempts,
        });
    }
    let uploads = list(
        "expired_leases",
        &[account, Arg::Value(Value::Time(at))],
        UPLOADS,
    )?;
    if !uploads.is_empty() {
        return Ok(Old::Uploads(uploads));
    }
    // A message with more attempts than one change removes waits until they
    // are old. Those after it do not wait for that.
    let (mut since, mut first) = (i64::MIN, [0; 16]);
    loop {
        let args = [
            Value::Bytes(relay.account.as_bytes()),
            Value::Time(at.saturating_sub(RETENTION_MS)),
            Value::Time(since),
            Value::Bytes(&first),
        ]
        .map(Arg::Value);
        let (mut found, mut last) = (Vec::new(), (since, first));
        let extent = snapshot::page(db, "retention_candidates", &args, |row| {
            last = (time(row, 4)?, id(row, 0)?);
            td_alloc::push_in(budget, &mut found, (last.1, id(row, 3)?)).map_err(capacity)
        })?;
        for (submission, blob) in found {
            let args = [account, Arg::Value(Value::Bytes(&submission))];
            let mut attempts = Vec::new();
            let extent = snapshot::page(db, "submission_attempt_ids", &args, |row| {
                td_alloc::push_in(budget, &mut attempts, id(row, 0)?).map_err(capacity)
            })?;
            if extent == Extent::Whole {
                return Ok(Old::Submission {
                    id: submission,
                    blob,
                    attempts,
                });
            }
        }
        match (extent, successor(last.1)) {
            (Extent::Cut, Some(next)) => (since, first) = (last.0, next),
            _ => return Ok(Old::Nothing),
        }
    }
}
