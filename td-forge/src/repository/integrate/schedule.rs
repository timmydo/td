//! Bounded operator passes. Never replace a live proposal.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn hex(buf: &mut [u8; 64], id: Id) -> Result<&str, Failure> {
    Ok(format_into(buf, format_args!("{id}")).map_err(|_| invalid())?)
}

pub(super) fn prepare(
    admission: &impl Reservations,
    path: &Path,
    identity: &str,
    suite: Option<&[u8; 32]>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_secs();
    let mut buf = [0; 1024];
    let who = format_into(&mut buf, format_args!("{identity} {now} +0000"))
        .map_err(|_| Failure::Usage)?
        .as_bytes();
    td_git::object::Committer::parse(who).ok_or(Failure::Usage)?;
    let queue = queue::read(admission, path)?;
    if suite.is_some_and(|s| *s != queue.policy.suite) {
        return Err(refs::Error::Stale.into());
    }
    let mut main = [0; 64];
    let against = hex(&mut main, queue.main)?;
    for item in &queue.items {
        if item.disposition != "pending" {
            continue;
        }
        let through = match &item.prepared {
            None => item.tip,
            Some(p) if p.state == "landed" => item.tip,
            Some(p) if p.state == "stale" => p.through,
            Some(_) => continue,
        };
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
                Err(Failure::Pack(Error::Limit)) => "limit",
                Err(
                    Failure::MissingSubmission
                    | Failure::MissingBranch
                    | Failure::Refs(refs::Error::Stale)
                    | Failure::StaleTip,
                ) => "moved",
                Err(e) => return Err(e),
            };
        writeln!(out, "{state} {} {}:{}", item.name, item.revision, item.tip)?;
    }
    Ok(out.flush()?)
}
