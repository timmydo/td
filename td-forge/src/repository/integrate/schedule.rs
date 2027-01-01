//! Bounded operator passes. Never replace a live proposal.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn hex(buf: &mut [u8; 64], id: Id) -> Result<&str, Failure> {
    Ok(format_into(buf, format_args!("{id}")).map_err(|_| invalid())?)
}

pub(super) enum Mode<'a> {
    Manual,
    Automatic(&'a [u8; 32]),
}

pub(super) fn committer<'a>(identity: &str, buf: &'a mut [u8; 1024]) -> Result<&'a [u8], Failure> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_secs();
    let who = format_into(buf, format_args!("{identity} {now} +0000"))
        .map_err(|_| Failure::Usage)?
        .as_bytes();
    td_git::object::Committer::parse(who).ok_or(Failure::Usage)?;
    Ok(who)
}

/// A `name` tells processes of one role apart.
pub(super) fn repeat(
    role: &str,
    name: Option<&str>,
    seconds: &str,
    mut pass: impl FnMut() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let delay = jobs::interval(seconds)?;
    let mut wait = delay;
    let mut stalled = stalled::Service::new(role, name);
    loop {
        use io::ErrorKind::*;
        use td_db_client::client::Error;
        let result = pass();
        stalled.tell(result.as_ref().err().and_then(Failure::passing));
        let error = match result {
            Ok(()) => {
                wait = delay;
                std::thread::sleep(delay);
                continue;
            }
            Err(e) => e,
        };
        let lack = error.passing();
        let cause: &dyn std::fmt::Display = match &error {
            _ if lack.is_some() => lack.as_ref().map_or(&"", |why| why),
            Failure::Io(e) | Failure::Unreached(e)
                if matches!(
                    e.kind(),
                    ConnectionRefused
                        | ConnectionReset
                        | ConnectionAborted
                        | BrokenPipe
                        | TimedOut
                        | WouldBlock
                        | Interrupted
                ) =>
            {
                e
            }
            Failure::Database(e @ (Error::Send(_) | Error::Receive(_))) => e,
            Failure::MirrorTransport => &"mirror publication unconfirmed",
            Failure::MirrorSending => &"another process still sends to this mirror",
            _ => return Err(error),
        };
        writeln!(
            io::stderr().lock(),
            "td-forge: {role}: {cause}, retrying in {}s",
            wait.as_secs()
        )?;
        std::thread::sleep(wait);
        wait = (wait * 2).min(delay.max(std::time::Duration::from_secs(60)));
    }
}

/// Prepare what needs a candidate, the bottom of each stack first.
pub(super) fn prepare(
    admission: &(impl Reservations + Sync),
    path: &Path,
    identity: &str,
    mode: Mode<'_>,
    seen: &mut Option<u64>,
    mut out: impl Write,
) -> Result<(), Failure> {
    stack::refresh(admission, path, seen)?;
    opinion::family::record(admission, path)?;
    // The next pass prepares what is left.
    for pass in 0..stack::MOST {
        if !round(admission, path, identity, &mode, pass == 0, &mut out)? {
            break;
        }
    }
    Ok(out.flush()?)
}

/// One pass over the queue. Whether it prepared a candidate that a PR on top
/// waits for.
fn round(
    admission: &(impl Reservations + Sync),
    path: &Path,
    identity: &str,
    mode: &Mode<'_>,
    first: bool,
    out: &mut impl Write,
) -> Result<bool, Failure> {
    let mut buf = [0; 1024];
    let who = committer(identity, &mut buf)?;
    let view = match mode {
        Mode::Manual => queue::View::Plain,
        Mode::Automatic(_) => queue::View::Blockers,
    };
    let queue = queue::select(admission, path, view)?;
    if matches!(mode, Mode::Automatic(s) if **s != queue.policy.suite) {
        return Err(refs::Error::Stale.into());
    }
    let mut more = false;
    let mut tell = |item: &queue::Item, state: &str| -> Result<(), Failure> {
        writeln!(out, "{state} {} {}:{}", item.name, item.revision, item.tip)?;
        let on_top = |i: &queue::Item| i.below() == Some(&item.name);
        more |= matches!(state, "prepared" | "empty") && queue.items.iter().any(on_top);
        Ok(())
    };
    for item in &queue.items {
        let (Some(through), Some(against)) = (item.selection(), item.base.against()) else {
            continue;
        };
        // The operator's own pass tries each again, once.
        if item.blocked.is_some() && !(first && matches!(mode, Mode::Manual)) {
            continue;
        }
        let state = match one(admission, path, &queue, item, (through, against), who)? {
            Some(state) => state,
            // Those below are prepared again, from the lowest that is replayed
            // otherwise now, unless the owner decided on one of them.
            None => {
                let mut upper = item;
                for _ in 0..stack::MOST {
                    let Some((lower, on)) = queue.lower(upper) else {
                        break;
                    };
                    let state = one(admission, path, &queue, lower, on, who)?;
                    tell(lower, state.unwrap_or("moved"))?;
                    if state.is_some() {
                        break;
                    }
                    upper = lower;
                }
                "moved"
            }
        };
        tell(item, state)?;
    }
    Ok(more)
}

/// Prepare one item's commits up to `through` onto `against` and say how that
/// went; none if what the candidate below was prepared to is no longer what
/// its replay gives.
fn one(
    admission: &(impl Reservations + Sync),
    path: &Path,
    queue: &queue::Queue,
    item: &queue::Item,
    (through, against): (Id, Id),
    who: &[u8],
) -> Result<Option<&'static str>, Failure> {
    use td_git::pack::Error;
    let (mut a, mut b, mut c) = ([0; 64], [0; 64], [0; 64]);
    let request = Request {
        pin: Pin {
            name: &item.name,
            revision: item.revision,
            tip: hex(&mut a, item.tip)?,
        },
        against: hex(&mut b, against)?,
        below: item.base.below(),
        through: hex(&mut c, through)?,
        who,
        previous: item.sequence,
        floor: item.stack.as_ref().and_then(|s| s.floor),
    };
    let state = match request.prepare(admission, path, Some((queue, item.decision)), io::sink()) {
        Ok(()) => "prepared",
        Err(Failure::Conflict(..)) => "conflict",
        Err(Failure::ExtraHeaders(_)) => "headers",
        Err(Failure::NoSelection) => "empty",
        Err(Failure::Pack(Error::NonLinear)) => "nonlinear",
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => "limit",
        Err(
            Failure::MissingSubmission
            | Failure::MissingBranch
            | Failure::Refs(refs::Error::Stale)
            | Failure::StaleTip,
        ) => "moved",
        Err(Failure::CandidateMismatch) if request.below.is_some() => return Ok(None),
        Err(e) if stack::unreadable(&e) => {
            stack::report(&item.name, &e);
            "unreadable"
        }
        Err(e) => return Err(e),
    };
    if matches!(state, "conflict" | "headers" | "empty" | "nonlinear") {
        return match persist(path, queue, &request, item.decision, state) {
            Ok(()) => Ok(Some(state)),
            Err(Failure::Refs(refs::Error::Stale)) => Ok(Some("moved")),
            Err(e) => Err(e),
        };
    }
    Ok(Some(state))
}

fn persist(
    path: &Path,
    queue: &queue::Queue,
    request: &Request<'_>,
    decision: u64,
    reason: &str,
) -> Result<(), Failure> {
    let below = request.below.as_ref();
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        if queue.ready.store_id != db.ready.store_id
            || queue.ready.store_epoch != db.ready.store_epoch
        {
            return Err(io::Error::other("preparation store changed").into());
        }
        apply(
            db,
            "block_preparation",
            &[
                Arg::Value(Text(request.pin.name)),
                Arg::Value(Uint(request.pin.revision)),
                Arg::Value(Text(request.pin.tip)),
                Arg::Value(Uint(request.previous)),
                Arg::Value(Uint(decision)),
                Arg::Value(Uint(queue.policy.version)),
                Arg::Value(Bytes(&queue.ready.store_epoch)),
                Arg::Value(Text(request.against)),
                Arg::Value(Text(request.through)),
                Arg::Value(Text(reason)),
                Arg::Value(below.map_or(Value::Null, |ticket| Bytes(ticket))),
            ],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_db_client::client::{Error, Refusal};

    #[test]
    fn live_queues_stop_on_operator_errors() {
        for refusal in [
            Refusal::Barrier,
            Refusal::Deadline,
            Refusal::Fatal,
            Refusal::Corrupt { blob: None },
            Refusal::SchemaChanged,
            Refusal::Denied,
        ] {
            let mut passes = 0;
            let result = repeat("queue", None, "1", || {
                passes += 1;
                assert_eq!(passes, 1);
                Err(Failure::Database(Error::Refused(refusal)))
            });
            assert!(matches!(result, Err(Failure::Database(Error::Refused(r))) if r==refusal));
        }
    }

    #[test]
    fn a_full_or_busy_store_ends_no_live_queue() {
        use td_db_client::wire::AbortReason;
        let mut answers = [
            Error::Aborted(AbortReason::Space),
            Error::Refused(Refusal::Busy),
            Error::Aborted(AbortReason::Deadline),
            Error::Aborted(AbortReason::Budget),
        ]
        .into_iter();
        let result = repeat("queue", None, "1", || match answers.next() {
            Some(e) => Err(Failure::Database(e)),
            None => Ok(()),
        });
        assert!(matches!(
            result,
            Err(Failure::Database(Error::Aborted(AbortReason::Budget)))
        ));
        assert!(answers.next().is_none());
    }
}
