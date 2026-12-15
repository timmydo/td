//! Only the trusted operator can claim or attest check work.
use super::*;

struct Job<'a> {
    id: [u8; 32],
    queue: &'a queue::Queue,
    item: &'a queue::Item,
    prepared: &'a queue::Prepared,
    prerequisite: Option<Pass>,
}

impl Job<'_> {
    fn stage(&self) -> &'static str {
        if self.prerequisite.is_some() {
            "record"
        } else {
            "full"
        }
    }

    fn context(&self) -> &[u8; 32] {
        if self.prerequisite.is_some() {
            &self.prepared.ticket
        } else {
            &self.prepared.context
        }
    }

    fn start(&self, path: &Path) -> Result<(), Failure> {
        let full = self.prerequisite.unwrap_or(Pass {
            attempt: 0,
            evidence: [0; 32],
        });
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            let epoch = db.ready.store_epoch;
            if db.ready.store_id != self.queue.ready.store_id
                || epoch != self.queue.ready.store_epoch
            {
                return Err(io::Error::other("check queue store changed").into());
            }
            apply(
                db,
                "claim_check",
                &[
                    Arg::Value(Bytes(&self.id)),
                    Arg::Value(Bytes(&self.prepared.ticket)),
                    Arg::Value(Bytes(&epoch)),
                    Arg::Value(Bytes(&self.queue.policy.suite)),
                    Arg::Value(Text(self.stage())),
                    Arg::Value(Bytes(self.context())),
                    Arg::Value(Uint(full.attempt)),
                    Arg::Value(Bytes(&full.evidence)),
                ],
            )
        })
    }

    fn write(&self, mut out: impl Write) -> io::Result<()> {
        let p = self.prepared;
        let policy = &self.queue.policy;
        write!(
            out,
            "{} {} {} {} {}:{} {} {} {} {} {} {} {} {} 1 ",
            Id::Sha256(self.id),
            self.stage(),
            Id::Sha256(p.ticket),
            self.item.name,
            self.item.revision,
            self.item.tip,
            p.source,
            p.through,
            self.queue.main,
            p.result,
            p.tree,
            policy.scope.name(),
            Id::Sha256(policy.suite),
            Id::Sha256(*self.context())
        )?;
        match self.prerequisite {
            None => writeln!(out, "0 -")?,
            Some(full) => writeln!(out, "{} {}", full.attempt, Id::Sha256(full.evidence))?,
        }
        out.flush()
    }
}

fn claim(
    admission: &impl Reservations,
    path: &Path,
    suite: &[u8; 32],
    dispatch: impl FnOnce(Job<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let queue = queue::read(admission, path)?;
    if &queue.policy.suite != suite {
        return Err(refs::Error::Stale.into());
    }
    for item in &queue.items {
        let Some(prepared) = item
            .prepared
            .as_ref()
            .filter(|_| item.disposition == "pending")
        else {
            continue;
        };
        let checks = &prepared.checks;
        let prerequisite = match prepared.state {
            "unchecked" => None,
            "await-record"
                if checks
                    .record
                    .as_ref()
                    .is_some_and(|c| c.state == "unchecked") =>
            {
                Some(Pass {
                    attempt: checks.full.attempt,
                    evidence: checks.full.evidence.ok_or_else(invalid)?,
                })
            }
            _ => continue,
        };
        let mut id = [0; 32];
        td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("job ID"))?;
        let job = Job {
            id,
            queue: &queue,
            item,
            prepared,
            prerequisite,
        };
        match job.start(path) {
            Ok(()) => return dispatch(job),
            Err(Failure::Refs(refs::Error::Stale)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn finish(path: &Path, job: &[u8; 32], verdict: &str, proof: &[u8; 32]) -> Result<(), Failure> {
    if !matches!(verdict, "pass" | "fail") {
        return Err(Failure::Usage);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        apply(
            db,
            "complete_check",
            &[
                Arg::Value(Bytes(job)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Text(verdict)),
                Arg::Value(Bytes(proof)),
            ],
        )
    })
}

fn log(path: &Path, pin: Pin<'_>, key: &[u8; 32], mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                db.query(
                    "job_log",
                    &[
                        Arg::Value(Uint(pin.revision)),
                        Arg::Value(Bytes(key)),
                        Arg::Value(Uint(after)),
                    ],
                    |row| {
                        after = number(&row, 0)?;
                        count += 1;
                        write!(
                            out,
                            "{after} {} {} {} {} ",
                            Id::Sha256(bytes(&row, 1)?),
                            Id::Sha256(bytes(&row, 2)?),
                            text(&row, 3)?,
                            text(&row, 4)?
                        )?;
                        if matches!(row.get(5), Some(Value::Null)) {
                            writeln!(out, "-")?;
                        } else {
                            writeln!(out, "{}", Id::Sha256(bytes(&row, 5)?))?;
                        }
                        Ok(())
                    },
                )?;
                if count < 32 {
                    return Ok(());
                }
            }
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn run(
    admission: &impl Reservations,
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let first = args.next().ok_or(Failure::Usage)?;
    match (command, args.next(), args.next(), args.next()) {
        ("claim-check", None, None, None) => {
            claim(admission, path, &checks::digest(arg(&first)?)?, |job| {
                job.write(out).map_err(Failure::CheckStarted)
            })
        }
        ("complete-check", Some(verdict), Some(proof), None) => finish(
            path,
            &checks::digest(arg(&first)?)?,
            arg(&verdict)?,
            &checks::digest(arg(&proof)?)?,
        ),
        ("job-log", Some(pin), Some(key), None) => log(
            path,
            Pin::parse(&first, &pin)?,
            &checks::digest(arg(&key)?)?,
            out,
        ),
        _ => Err(Failure::Usage),
    }
}
