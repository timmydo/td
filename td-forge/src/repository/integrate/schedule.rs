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

pub(super) fn repeat(
    role: &str,
    seconds: &str,
    mut pass: impl FnMut() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let delay = jobs::interval(seconds)?.ok_or(Failure::Usage)?;
    let mut wait = delay;
    loop {
        use io::ErrorKind::*;
        use td_db_client::client::{Error, Refusal};
        let error = match pass() {
            Ok(()) => {
                wait = delay;
                std::thread::sleep(delay);
                continue;
            }
            Err(e) => e,
        };
        let cause: &dyn std::fmt::Display = match &error {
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
            Failure::Database(
                e @ (Error::Send(_) | Error::Receive(_) | Error::Refused(Refusal::Busy)),
            ) => e,
            Failure::MirrorTransport => &"mirror publication unconfirmed",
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

pub(super) fn prepare(
    admission: &impl Reservations,
    path: &Path,
    identity: &str,
    mode: Mode<'_>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut buf = [0; 1024];
    let who = committer(identity, &mut buf)?;
    let view = match mode {
        Mode::Manual => queue::View::Plain,
        Mode::Automatic(_) => queue::View::Blockers,
    };
    let queue = queue::select(admission, path, view)?;
    if matches!(mode, Mode::Automatic(s) if *s != queue.policy.suite) {
        return Err(refs::Error::Stale.into());
    }
    let mut main = [0; 64];
    let against = hex(&mut main, queue.main)?;
    for item in &queue.items {
        let Some(through) = item.selection() else {
            continue;
        };
        if item.blocked.is_some() {
            continue;
        }
        let mut tip = [0; 64];
        let mut last = [0; 64];
        let request = Request {
            pin: Pin {
                name: &item.name,
                revision: item.revision,
                tip: hex(&mut tip, item.tip)?,
            },
            against,
            through: hex(&mut last, through)?,
            who,
            previous: item.sequence,
        };
        use td_git::pack::Error;
        let state =
            match request.prepare(admission, path, Some((&queue, item.decision)), io::sink()) {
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
                Err(e) => return Err(e),
            };
        let state = if matches!(state, "conflict" | "headers" | "empty" | "nonlinear") {
            match persist(path, &queue, &request, item.decision, state) {
                Ok(()) => state,
                Err(Failure::Refs(refs::Error::Stale)) => "moved",
                Err(e) => return Err(e),
            }
        } else {
            state
        };
        writeln!(out, "{state} {} {}:{}", item.name, item.revision, item.tip)?;
    }
    Ok(out.flush()?)
}

fn persist(
    path: &Path,
    queue: &queue::Queue,
    request: &Request<'_>,
    decision: u64,
    reason: &str,
) -> Result<(), Failure> {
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
            let result = repeat("queue", "1", || {
                passes += 1;
                assert_eq!(passes, 1);
                Err(Failure::Database(Error::Refused(refusal)))
            });
            assert!(matches!(result, Err(Failure::Database(Error::Refused(r))) if r==refusal));
        }
    }
}
