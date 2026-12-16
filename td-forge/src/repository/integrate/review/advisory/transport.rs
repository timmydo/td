//! One outbound worker poll, one non-retryable disclosure at most.
use super::*;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

const MAGIC: &[u8] = b"td-forge advisory 1\n";

fn policy_digest(model: &str, cents: u64) -> Token {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update(&cents.to_be_bytes());
    hash.update(model.as_bytes());
    hash.finalize()
}

fn receive<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn read_frame(
    admission: &impl Reservations,
    mut input: impl Read,
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let size = u32::from_be_bytes(receive(&mut input)?) as usize;
    if size > limit {
        return Err(invalid().into());
    }
    let mut data = td_alloc::filled_vec(admission, size, 0).map_err(|_| refs::Error::Allocation)?;
    input.read_exact(&mut data)?;
    Ok(data)
}

fn send_frame(mut out: impl Write, body: &[u8]) -> io::Result<()> {
    out.write_all(
        &u32::try_from(body.len())
            .map_err(|_| invalid())?
            .to_be_bytes(),
    )?;
    out.write_all(body)
}

struct Job {
    token: Token,
    version: u64,
    input: Token,
}

fn next(path: &Path, name: &str, policy: Token) -> Result<Option<Job>, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let cfg = configured(db)?
                .filter(|a| {
                    a.cents > 0
                        && a.name.as_str() == name
                        && policy_digest(a.model.as_str(), a.cents) == policy
                })
                .ok_or(refs::Error::Stale)?;
            let epoch = db.ready.store_epoch;
            let mut job = None;
            // The query limit bounds the outer branches before the
            // joins. Pick the first matching request after filtering.
            db.query(
                "queued_briefings",
                &[Arg::Value(Uint(cfg.version)), Arg::Value(Bytes(&epoch))],
                |r| {
                    if job.is_none() {
                        job = Some(Job {
                            token: bytes(&r, 0)?,
                            version: cfg.version,
                            input: bytes(&r, 1)?,
                        });
                    }
                    Ok(())
                },
            )?;
            Ok(job)
        })
    })
}

fn check_report(body: &[u8]) -> io::Result<()> {
    let text = std::str::from_utf8(body).map_err(|_| invalid())?;
    if text.trim().is_empty() || text.contains('\0') || !diff::fits_review(body, MAX_REPORT) {
        return Err(invalid());
    }
    Ok(())
}

fn permanent_replay_error(error: &Failure) -> bool {
    match error {
        Failure::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::NotFound
        ),
        Failure::Pack(e) => !matches!(e, Error::Allocation | Error::Read),
        Failure::CandidateMismatch
        | Failure::Conflict(..)
        | Failure::ExtraHeaders(_)
        | Failure::NoSelection
        | Failure::MergeCommit
        | Failure::PathLimit => true,
        _ => false,
    }
}

impl Job {
    fn prepare(
        &self,
        admission: &impl Reservations,
        ticket: &Ticket,
        selected: Selected,
    ) -> Result<Vec<u8>, Failure> {
        let data = diff::briefing(admission, ticket, selected)?;
        if Sha256::digest(&data) != self.input {
            return Err(Failure::CandidateMismatch);
        }
        Ok(data)
    }

    fn claim(&self, path: &Path) -> Result<(), Failure> {
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            guarded(
                db,
                &self.token,
                self.version,
                "claim_briefing",
                &[
                    Arg::Value(Bytes(&self.token)),
                    Arg::Value(Uint(self.version)),
                    Arg::Value(Bytes(&self.input)),
                ],
            )
        })
    }

    fn fail(&self, path: &Path) -> Result<(), Failure> {
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            apply(db, "fail_briefing", &[Arg::Value(Bytes(&self.token))])
        })
    }

    fn exchange(
        &self,
        admission: &impl Reservations,
        path: &Path,
        data: &[u8],
        mut input: impl Read,
        mut out: impl Write,
    ) -> Result<Token, Failure> {
        out.write_all(MAGIC)?;
        send_frame(&mut out, data)?;
        out.write_all(&self.token)?;
        out.write_all(&self.input)?;
        out.flush()?;
        if receive::<32>(&mut input)? != self.token || receive::<32>(&mut input)? != self.input {
            return Err(invalid().into());
        }
        let report = read_frame(admission, &mut input, MAX_REPORT)?;
        crate::require_eof(input)?;
        check_report(&report)?;
        connect(|db| {
            let store = Objects::open(path, &db.ready.store_id, false)?;
            // Avoid staging a late report. Recheck atomically at registration.
            let epoch = db.ready.store_epoch;
            apply(
                db,
                "guard_briefing",
                &[
                    Arg::Value(Bytes(&self.token)),
                    Arg::Value(Bytes(&epoch)),
                    Arg::Value(Uint(self.version)),
                ],
            )?;
            let digest = reports::retain(admission, store.external(), &report)?;
            guarded(
                db,
                &self.token,
                self.version,
                "keep_briefing",
                &[
                    Arg::Value(Bytes(&self.token)),
                    Arg::Value(Bytes(&digest)),
                    Arg::Value(Uint(report.len() as u64)),
                ],
            )?;
            Ok(digest)
        })
    }
}

pub(super) fn serve(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut input = io::stdin().lock();
    if receive::<{ MAGIC.len() }>(&mut input)? != MAGIC {
        return Err(invalid().into());
    }
    let Some(job) = next(path, name, receive(&mut input)?)? else {
        out.write_all(MAGIC)?;
        send_frame(&mut out, &[])?;
        return Ok(out.flush()?);
    };
    let (ticket, selected, ()) = Ticket::load(admission, path, &job.token, |_, _, _, _, _| Ok(()))?;
    // Transient failures before disclosure leave the request queued. A
    // permanently unreadable replay would starve the rest of the queue.
    let data = match job.prepare(admission, &ticket, selected) {
        Err(e) if !permanent_replay_error(&e) => return Err(e),
        other => other,
    };
    job.claim(path)?;
    match data.and_then(|data| job.exchange(admission, path, &data, input, &mut out)) {
        Ok(digest) => {
            out.write_all(&digest)?;
            Ok(out.flush()?)
        }
        // A completion whose reply was lost may still commit.
        Err(e @ (Failure::Uncertain(_) | Failure::Refs(refs::Error::Stale))) => Err(e),
        Err(e) => {
            job.fail(path)?;
            Err(e)
        }
    }
}

fn pipe<T>(
    process: &mut Command,
    run: impl FnOnce(ChildStdin, ChildStdout) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut child = process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = match (child.stdin.take(), child.stdout.take()) {
        (Some(to), Some(from)) => run(to, from),
        _ => Err(invalid().into()),
    };
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let value = result?;
    if !status.success() {
        return Err(invalid().into());
    }
    Ok(value)
}

fn review(
    admission: &impl Reservations,
    agent: &mut Command,
    data: &[u8],
) -> Result<Vec<u8>, Failure> {
    let mut report =
        td_alloc::filled_vec(admission, MAX_REPORT, 0u8).map_err(|_| refs::Error::Allocation)?;
    pipe(agent, |mut to, mut from| {
        to.write_all(data)?;
        drop(to);
        let n = io::copy(&mut from, &mut report.as_mut_slice())?;
        report.truncate(n as usize);
        check_report(&report)?;
        Ok(report)
    })
}

fn poll(
    admission: &impl Reservations,
    policy: &Token,
    transport: &mut Command,
    agent: &mut Command,
) -> Result<Option<(Token, Token)>, Failure> {
    pipe(transport, |mut to, mut from| {
        to.write_all(MAGIC)?;
        to.write_all(policy)?;
        if receive::<{ MAGIC.len() }>(&mut from)? != MAGIC {
            return Err(invalid().into());
        }
        let data = read_frame(admission, &mut from, diff::MAX_INPUT)?;
        if data.is_empty() {
            drop(to);
            crate::require_eof(from)?;
            return Ok(None);
        }
        let token = receive::<32>(&mut from)?;
        let input = receive::<32>(&mut from)?;
        if Sha256::digest(&data) != input {
            return Err(invalid().into());
        }
        let report = review(admission, agent, &data);
        to.write_all(&token)?;
        to.write_all(&input)?;
        send_frame(&mut to, report.as_deref().unwrap_or_default())?;
        drop(to);
        let report = match report {
            Ok(report) => report,
            Err(e) => {
                // An empty frame is explicit failure. Give the peer time
                // to record it before closing the transport.
                crate::require_eof(from)?;
                return Err(e);
            }
        };
        let digest = receive::<32>(&mut from)?;
        crate::require_eof(from)?;
        if digest != Sha256::digest(&report) {
            return Err(invalid().into());
        }
        Ok(Some((token, digest)))
    })
}

pub(crate) fn worker(
    admission: &impl Reservations,
    model: &std::ffi::OsStr,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (Some(cents), Some(agent), Some(mode)) = (args.next(), args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let (model, cents) = (arg(model)?, revision_number(arg(&cents)?)?);
    validate(model, cents)?;
    if !Path::new(&agent).is_absolute() {
        return Err(Failure::Usage);
    }
    jobs::managed::executable(Path::new(&agent))?;
    let mut agent = Command::new(agent);
    agent.current_dir("/").args([
        "review",
        "--model",
        model,
        "--effort",
        "high",
        "--max-cost",
        dollars(&mut [0; 32], cents)?,
    ]);
    let policy = policy_digest(model, cents);
    let delay = jobs::interval(arg(&mode)?)?;
    let argv = jobs::program(admission, args)?;
    let (exe, args) = argv.split_first().ok_or(Failure::Usage)?;
    let mut transport = Command::new(exe);
    transport.args(args).stderr(Stdio::null());
    loop {
        match poll(admission, &policy, &mut transport, &mut agent) {
            Ok(Some((token, digest))) => {
                writeln!(out, "complete {} {}", Id::Sha256(token), Id::Sha256(digest))?
            }
            Ok(None) if delay.is_none() => writeln!(out, "idle")?,
            Ok(None) => (),
            Err(_) if delay.is_some() => writeln!(
                io::stderr().lock(),
                "td-forge: advisory poll failed. Inspect the ticket and private worker trace."
            )?,
            Err(e) => return Err(e),
        }
        out.flush()?;
        let Some(delay) = delay else { return Ok(()) };
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_display_budget() {
        let mut report = vec![b'\r'; MAX_REPORT / 2 - 1];
        report.push(b'x');
        assert!(check_report(&report).is_ok());
        report.extend_from_slice(b"\r\r");
        assert!(check_report(&report).is_err());
    }

    #[test]
    fn retry_transient_failures_only_before_claim() {
        for e in [
            Failure::Io(io::ErrorKind::TimedOut.into()),
            Failure::Refs(refs::Error::Allocation),
            Failure::Pack(Error::Allocation),
            Failure::Pack(Error::Read),
        ] {
            assert!(!permanent_replay_error(&e));
        }
        for e in [
            Failure::Io(io::ErrorKind::UnexpectedEof.into()),
            Failure::Pack(Error::Checksum),
            Failure::CandidateMismatch,
        ] {
            assert!(permanent_replay_error(&e));
        }
    }
}
