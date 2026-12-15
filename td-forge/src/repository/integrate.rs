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
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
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
