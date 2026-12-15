//! Local protected main and operator integration policy.
use super::*;

#[derive(Clone, Copy)]
enum Scope {
    Topic,
    Candidate,
}

impl Scope {
    fn parse(s: &str) -> Result<Self, Failure> {
        match s {
            "topic" => Ok(Self::Topic),
            "candidate" => Ok(Self::Candidate),
            _ => Err(Failure::Usage),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Topic => "topic",
            Self::Candidate => "candidate",
        }
    }
}

struct Policy {
    version: u64,
    scope: Scope,
    suite: [u8; 32],
}

pub(super) fn protected(db: &mut Db<'_>) -> Result<bool, Failure> {
    Ok(policy(db)?.is_some())
}

fn policy(db: &mut Db<'_>) -> Result<Option<Policy>, Failure> {
    let mut result = None;
    db.query("policy", &[], |r| {
        result = Some(Policy {
            version: number(&r, 0)?,
            scope: Scope::parse(text(&r, 1)?).map_err(|_| invalid())?,
            suite: bytes(&r, 2)?,
        });
        Ok(())
    })?;
    Ok(result)
}

fn apply(db: &mut Db<'_>, name: &str, args: &[Arg<'_>]) -> Result<(), Failure> {
    if !db.txn(&[CallIn {
        statement: db.statement(name)?,
        args,
    }])? {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

fn arg(s: &std::ffi::OsStr) -> Result<&str, Failure> {
    s.to_str().ok_or(Failure::Usage)
}

pub(crate) fn run(
    admission: &impl Reservations,
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if matches!(command, "approve" | "candidate-status") {
        let ticket = args.next().ok_or(Failure::Usage)?;
        let ticket = checks::digest(arg(&ticket)?)?;
        if command == "candidate-status" && args.next().is_none() {
            return status(path, &ticket, out);
        }
        let ("approve", Some(id), Some(n), Some(e), None) =
            (command, args.next(), args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        let result = arg(&id)?;
        if Id::from_hex(Format::Sha1, result).is_none()
            && Id::from_hex(Format::Sha256, result).is_none()
        {
            return Err(Failure::Usage);
        }
        let pass = Pass {
            attempt: revision_number(arg(&n)?)?,
            evidence: checks::digest(arg(&e)?)?,
        };
        return connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            let epoch = db.ready.store_epoch;
            let guard = pass.guard(&ticket, &epoch, result);
            apply(db, "approve", &guard)
        });
    }
    if matches!(command, "prepare" | "candidate-log") {
        let (Some(topic), Some(pin)) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let pin = Pin::parse(&topic, &pin)?;
        if command == "candidate-log" {
            if args.next().is_some() {
                return Err(Failure::Usage);
            }
            return history(path, pin, out);
        }
        let (Some(against), Some(through), Some(who), Some(prev), None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(Failure::Usage);
        };
        let request = Request {
            pin,
            against: arg(&against)?,
            through: arg(&through)?,
            who: who.as_encoded_bytes(),
            previous: previous_number(arg(&prev)?)?,
        };
        return request.prepare(admission, path, out);
    }
    if command == "main-policy" && args.next().is_none() {
        return connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            let settings = db.snapshot(|db| {
                current(db)?;
                policy(db)
            })?;
            if let Some(p) = settings {
                writeln!(
                    out,
                    "{} {} {}",
                    p.version,
                    p.scope.name(),
                    Id::Sha256(p.suite)
                )?;
            } else {
                writeln!(out, "unprotected")?;
            }
            Ok(out.flush()?)
        });
    }
    let ("protect-main", Some(tip), Some(previous), Some(scope), Some(suite), None) = (
        command,
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let tip = arg(&tip)?;
    let previous = previous_number(arg(&previous)?)?;
    if previous == u64::MAX
        || (Id::from_hex(Format::Sha1, tip).is_none()
            && Id::from_hex(Format::Sha256, tip).is_none())
    {
        return Err(Failure::Usage);
    }
    let scope = Scope::parse(arg(&scope)?)?;
    let suite = checks::digest(arg(&suite)?)?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        apply(
            db,
            "protect",
            &[
                Arg::Value(Text(tip)),
                Arg::Value(Uint(previous)),
                Arg::Value(Text(scope.name())),
                Arg::Value(Bytes(&suite)),
            ],
        )
    })
}

const MAIN: &str = "refs/heads/main";

fn history(path: &Path, pin: Pin<'_>, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                db.query(
                    "plans",
                    &[Arg::Value(Uint(pin.revision)), Arg::Value(Uint(after))],
                    |r| {
                        after = number(&r, 0)?;
                        writeln!(
                            out,
                            "{after} {} {} {} {} {} {} {} {} {} {}",
                            Id::Sha256(bytes(&r, 1)?),
                            text(&r, 2)?,
                            text(&r, 3)?,
                            text(&r, 4)?,
                            text(&r, 5)?,
                            number(&r, 6)?,
                            number(&r, 7)?,
                            text(&r, 8)?,
                            Id::Sha256(bytes(&r, 9)?),
                            Id::Sha256(bytes(&r, 10)?)
                        )?;
                        count += 1;
                        Ok(())
                    },
                )?;
                if count < 32 {
                    return Ok(());
                }
            }
        })?;
        Ok(out.flush()?)
    })
}

fn same_store(db: &Db<'_>, pair: &Pair<'_>) -> Result<(), Failure> {
    if db.ready.store_id != pair.ready.store_id || db.ready.store_epoch != pair.ready.store_epoch {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

struct Request<'a> {
    pin: Pin<'a>,
    against: &'a str,
    through: &'a str,
    who: &'a [u8],
    previous: u64,
}

impl Request<'_> {
    fn prepare(
        &self,
        admission: &impl Reservations,
        path: &Path,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        use td_git::object::{Commit, Committer};
        let sequence = self.previous.checked_add(1).ok_or(Failure::Usage)?;
        let last = self.pin.parse_id(self.through)?;
        self.pin.parse_id(self.against)?;
        let who = Committer::parse(self.who).ok_or(Failure::Usage)?;
        let lease = [
            Arg::Value(Text(self.pin.name)),
            Arg::Value(Uint(self.pin.revision)),
            Arg::Value(Text(self.pin.tip)),
        ];
        let (pair, (policy, decision)) = select_with(
            admission,
            path,
            (self.pin.name, self.pin.tip),
            (MAIN, self.against),
            Some(&self.pin),
            |db| {
                let p = policy(db)?.ok_or(refs::Error::Stale)?;
                let mut decision = None;
                db.query("preparation", &lease, |r| {
                    if number(&r, 1)? == self.previous {
                        decision = Some(number(&r, 0)?);
                    }
                    Ok(())
                })?;
                Ok((p, decision.ok_or(refs::Error::Stale)?))
            },
        )?;
        let (id, tree) = pair.inspect(admission, |topic, target| {
            let mut commits = Vec::new();
            topic.landing_series(target, last, who, &mut commits)?;
            let rev = commits.last().ok_or_else(invalid)?;
            let commit = Commit::parse(pair.tip.format(), &rev.body).ok_or_else(invalid)?;
            Ok((rev.id, commit.tree))
        })?;
        let mut hash = Sha256::new();
        hash.update(b"td-forge suite v1\0");
        hash.update(&pair.ready.store_id);
        hash.update(&pair.ready.store_epoch);
        hash.update(&policy.version.to_be_bytes());
        hash.update(&policy.suite);
        hash.update(&self.pin.revision.to_be_bytes());
        hash.update(last.as_bytes());
        if matches!(policy.scope, Scope::Candidate) {
            hash.update(pair.target.id.as_bytes());
            hash.update(id.as_bytes());
        }
        let context = hash.finalize();
        let mut token = [0u8; 32];
        td_primitives::random::fill(&mut token).map_err(|_| io::Error::other("candidate ID"))?;
        let mut a = [0; 64];
        let mut b = [0; 64];
        let result = format_into(&mut a, format_args!("{id}")).map_err(|_| invalid())?;
        let tree = format_into(&mut b, format_args!("{tree}")).map_err(|_| invalid())?;
        let [topic, revision, tip] = lease;
        connect(|db| {
            same_store(db, &pair)?;
            apply(
                db,
                "prepare",
                &[
                    topic,
                    revision,
                    tip,
                    Arg::Value(Uint(self.previous)),
                    Arg::Value(Bytes(&token)),
                    Arg::Value(Bytes(&pair.ready.store_epoch)),
                    Arg::Value(Text(self.through)),
                    Arg::Value(Text(self.against)),
                    Arg::Value(Text(result)),
                    Arg::Value(Text(tree)),
                    Arg::Value(Bytes(self.who)),
                    Arg::Value(Uint(decision)),
                    Arg::Value(Uint(policy.version)),
                    Arg::Value(Bytes(&context)),
                ],
            )
        })?;
        writeln!(
            out,
            "{sequence} {} {} {} {result} {tree} {decision} {} {} {} {}",
            Id::Sha256(token),
            self.through,
            self.against,
            policy.version,
            policy.scope.name(),
            Id::Sha256(policy.suite),
            Id::Sha256(context)
        )
        .and_then(|()| out.flush())
        .map_err(Failure::Prepared)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pass {
    attempt: u64,
    evidence: [u8; 32],
}

impl Pass {
    fn guard<'a>(
        &'a self,
        ticket: &'a [u8; 32],
        epoch: &'a [u8; 16],
        result: &'a str,
    ) -> [Arg<'a>; 5] {
        [
            Arg::Value(Bytes(ticket)),
            Arg::Value(Bytes(epoch)),
            Arg::Value(Text(result)),
            Arg::Value(Uint(self.attempt)),
            Arg::Value(Bytes(&self.evidence)),
        ]
    }
}

fn approved(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<Option<Pass>, Failure> {
    let mut result = None;
    db.query("approval", &[Arg::Value(Bytes(ticket))], |r| {
        result = Some(Pass {
            attempt: number(&r, 0)?,
            evidence: bytes(&r, 1)?,
        });
        Ok(())
    })?;
    Ok(result)
}

fn status(path: &Path, ticket: &[u8; 32], mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut key = None;
            let epoch = db.ready.store_epoch;
            db.query(
                "eligibility",
                &[Arg::Value(Bytes(ticket)), Arg::Value(Bytes(&epoch))],
                |r| {
                    let Some(Value::Bool(current)) = r.get(2) else {
                        return Err(invalid().into());
                    };
                    key = Some((number(&r, 0)?, bytes::<32>(&r, 1)?, current));
                    Ok(())
                },
            )?;
            let (revision, context, current) = key.ok_or(Failure::MissingCandidate)?;
            let mut state = "unchecked";
            let mut attempt = 0;
            let mut digest = None;
            db.query(
                "latest",
                &[Arg::Value(Uint(revision)), Arg::Value(Bytes(&context))],
                |r| {
                    attempt = number(&r, 0)?;
                    state = match text(&r, 1)? {
                        "pass" => "pass",
                        "fail" => "fail",
                        "running" => "running",
                        _ => return Err(invalid().into()),
                    };
                    if state != "running" {
                        digest = Some(bytes::<32>(&r, 2)?);
                    }
                    Ok(())
                },
            )?;
            let approval = approved(db, ticket)?;
            if !current {
                state = "stale";
            } else if let Some(p) = approval {
                state = if state == "pass" && p.attempt == attempt && Some(p.evidence) == digest {
                    "approved"
                } else {
                    "stale"
                };
            }
            write!(out, "{state} {attempt} ")?;
            if let Some(d) = digest {
                write!(out, "{}", Id::Sha256(d))?;
            } else {
                out.write_all(b"-")?;
            }
            if let Some(p) = approval {
                writeln!(out, " {} {}", p.attempt, Id::Sha256(p.evidence))?;
            } else {
                writeln!(out, " 0 -")?;
            }
            Ok(out.flush()?)
        })
    })
}
