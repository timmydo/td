//! Checks put back for the builders (DESIGN.md, "Retry a check").
use super::*;

/// The key of the check that a retry names, in the state it names.
struct Named {
    key: [u8; 32],
    /// It is of the push itself, whatever may land.
    own: bool,
}

const NOTHING: Failure = Failure::Review(
    "that check decides nothing now: the push, main, its approval or the ticket is another; \
     see queue",
);

/// Why a group's branch is not what was checked.
const GONE: &str =
    "was pushed again, decided, landed or put on another main since, or its approval \
                    ended: that check is over";

/// Hand the check that a job ran to the next builder that is free for it.
pub(super) fn run(
    admission: &impl Reservations,
    path: &Path,
    suite: &[u8; 32],
    retry: &Retry,
    mut out: impl Write,
) -> Result<(), Failure> {
    let named = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        named(db, retry)
    })?;
    if !named.own {
        landing(admission, path, retry, &named.key)?;
    }
    let job = [Arg::Value(Bytes(&retry.job))];
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let args = [
            Arg::Value(Bytes(&retry.job)),
            Arg::Value(Bytes(&retry.ticket)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Bytes(suite)),
            Arg::Value(Text(retry.state)),
        ];
        match apply(db, "retry_check", &args) {
            Err(Failure::Refs(refs::Error::Stale)) => {
                // It may have changed since.
                self::named(db, retry)?;
                return Err(NOTHING);
            }
            result => result?,
        }
        db.query("job_check", &job, |r| {
            let attempt = number(&r, 2)?.checked_add(1).ok_or_else(invalid)?;
            writeln!(
                out,
                "waiting {} {}:{} {} {attempt}",
                text(&r, 5)?,
                number(&r, 0)?,
                text(&r, 6)?,
                Id::Sha256(bytes(&r, 1)?)
            )
            .and_then(|()| out.flush())
            .map_err(Failure::CheckStarted)
        })
    })
}

/// The check named, or why it is not to be retried under that name.
fn named(db: &mut Db<'_>, retry: &Retry) -> Result<Named, Failure> {
    let mut found = Err(Failure::Review("no job of this forge has that ID"));
    db.query("job_check", &[Arg::Value(Bytes(&retry.job))], |r| {
        found = if !stack::flag(&r, 4)? {
            Err(Failure::Review(
                "the check has a later attempt than that job's; see check-log",
            ))
        } else if text(&r, 3)? != retry.state {
            Err(Failure::Review(
                "that job is not in that state; see job-log",
            ))
        } else {
            Ok(Named {
                key: bytes(&r, 1)?,
                own: stack::flag(&r, 7)?,
            })
        };
        Ok::<_, Failure>(())
    })?;
    found
}

/// Refuse a check that only a landing by itself needs while there can be
/// none: no builder would take it. What holds it back later, it waits for.
fn landing(
    admission: &impl Reservations,
    path: &Path,
    retry: &Retry,
    key: &[u8; 32],
) -> Result<(), Failure> {
    let (paused, held) = connect(|db| {
        db.snapshot(|db| {
            let mut line = standing::line(admission, db)?;
            let members = group::members(admission, db, key)?;
            // A builder is given only what is in the line.
            let mut out = members.iter().find_map(|member| {
                let mark = line.iter().find(|m| member.is(m));
                Some((&member.topic, mark.map_or(Some(GONE), |m| m.out())?))
            });
            if members.is_empty() {
                if !standing::again(&mut line, &retry.ticket, key) {
                    return Err(NOTHING);
                }
                let mark = line.iter().find(|m| m.ticket == Some(retry.ticket));
                out = mark.and_then(|m| Some((&m.consent.topic, m.out()?)));
            }
            let held = match out {
                Some((topic, why)) => Some(Failure::Barred(
                    td_alloc::string_in(admission, topic).map_err(|_| refs::Error::Allocation)?,
                    why,
                )),
                None => None,
            };
            Ok((standing::pause(db)?.paused, held))
        })
    })?;
    if paused {
        return Err(Failure::Review(
            "only an automatic landing needs that check, and those are paused: \
             resume-landing lifts that",
        ));
    }
    if !standing::allowed(admission, path)? {
        return Err(Failure::Review(
            "only an automatic landing needs that check, and main's policy allows none; \
             see landing-policy",
        ));
    }
    held.map_or(Ok(()), Err)
}

/// Attempts read at once, as `running_attempts` does.
const LOOK: usize = 64;

/// End the running jobs that no builder was given. Only for a forge where
/// nobody runs a check by hand.
pub(super) fn free(path: &Path) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut last = (0, [0; 32], 0);
        loop {
            let mut found = [last; LOOK];
            let mut count = 0;
            let (revision, key, attempt) = &last;
            let args = [
                Arg::Value(Uint(*revision)),
                Arg::Value(Bytes(key)),
                Arg::Value(Uint(*attempt)),
            ];
            db.query("running_attempts", &args, |r| {
                *found.get_mut(count).ok_or_else(invalid)? =
                    (number(&r, 0)?, bytes(&r, 1)?, number(&r, 2)?);
                count += 1;
                Ok(())
            })?;
            for (revision, key, attempt) in found.iter().take(count) {
                let args = [
                    Arg::Value(Uint(*revision)),
                    Arg::Value(Bytes(key)),
                    Arg::Value(Uint(*attempt)),
                ];
                let mut job = None;
                db.query("unheld_job", &args, |r| {
                    job = Some(bytes::<32>(&r, 0)?);
                    Ok(())
                })?;
                let Some(job) = job else {
                    continue;
                };
                match apply(db, "free_job", &[Arg::Value(Bytes(&job))]) {
                    // It ended by itself meanwhile.
                    Ok(()) | Err(Failure::Refs(refs::Error::Stale)) => {}
                    Err(e) => return Err(e),
                }
            }
            match count.checked_sub(1).and_then(|n| found.get(n)) {
                Some(at) => last = *at,
                None => return Ok(()),
            }
        }
    })
}
