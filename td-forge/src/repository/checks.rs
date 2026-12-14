//! Trusted operator check evidence, scoped to one received revision.
use super::*;

pub(super) fn digest(s: &str) -> Result<[u8; 32], Failure> {
    let Some(Id::Sha256(bytes)) = Id::from_hex(Format::Sha256, s) else {
        return Err(Failure::Usage);
    };
    Ok(bytes)
}

fn write_attempt(out: &mut impl Write, row: &Row<'_>) -> Result<u64, Failure> {
    let attempt = number(row, 0)?;
    let state = text(row, 1)?;
    if matches!(row.get(2), Some(Value::Null)) {
        writeln!(out, "{attempt} {state} -")?;
    } else {
        writeln!(out, "{attempt} {state} {}", Id::Sha256(bytes(row, 2)?))?;
    }
    Ok(attempt)
}

struct Check<'a> {
    pin: Pin<'a>,
    context: [u8; 32],
}

impl Check<'_> {
    fn read(&self, db: &mut Db<'_>, history: bool, out: &mut impl Write) -> Result<(), Failure> {
        db.snapshot(|db| {
            let name = Arg::Value(Text(self.pin.name));
            let revision = Arg::Value(Uint(self.pin.revision));
            let context = Arg::Value(Bytes(&self.context));
            if !history {
                let mut found = false;
                db.query(
                    "active_submission",
                    &[name, revision, Arg::Value(Text(self.pin.tip))],
                    |_| {
                        found = true;
                        Ok(())
                    },
                )?;
                if !found {
                    return Err(Failure::MissingSubmission);
                }
                let mut empty = true;
                db.query("latest", &[revision, context], |row| {
                    write_attempt(out, &row)?;
                    empty = false;
                    Ok(())
                })?;
                if empty {
                    writeln!(out, "unchecked")?;
                }
                return Ok(());
            }
            self.pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                db.query(
                    "check_history",
                    &[revision, context, Arg::Value(Uint(after))],
                    |row| {
                        count += 1;
                        after = write_attempt(out, &row)?;
                        Ok(())
                    },
                )?;
                if count < 64 {
                    return Ok(());
                }
            }
        })
    }

    fn record(
        &self,
        db: &mut Db<'_>,
        number: u64,
        result: Option<(&str, [u8; 32])>,
    ) -> Result<(), Failure> {
        let mut fields = [
            Arg::Value(Text(self.pin.name)),
            Arg::Value(Uint(self.pin.revision)),
            Arg::Value(Text(self.pin.tip)),
            Arg::Value(Bytes(&self.context)),
            Arg::Value(Uint(number)),
            Arg::Value(Value::Null),
            Arg::Value(Value::Null),
        ];
        let call = if let Some((status, ref evidence)) = result {
            let [.., state, proof] = &mut fields;
            *state = Arg::Value(Text(status));
            *proof = Arg::Value(Bytes(evidence));
            CallIn {
                statement: db.statement("finish_check")?,
                args: &fields,
            }
        } else {
            CallIn {
                statement: db.statement("start_check")?,
                args: fields.get(..5).ok_or_else(invalid)?,
            }
        };
        if !db.txn(&[call])? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    }
}

pub(crate) fn run(
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (Some(name), Some(pin), Some(context)) = (args.next(), args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let check = Check {
        pin: Pin::parse(&name, &pin)?,
        context: digest(context.to_str().ok_or(Failure::Usage)?)?,
    };
    let (n, state, proof) = (args.next(), args.next(), args.next());
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    enum Action<'a> {
        Read(bool),
        Start(u64),
        Finish(u64, &'a str, [u8; 32]),
    }
    let action = match (command, n.as_deref(), state.as_deref(), proof.as_deref()) {
        ("check-status" | "check-log", None, None, None) => Action::Read(command == "check-log"),
        ("start-check", Some(n), None, None) => {
            let prev = previous_number(n.to_str().ok_or(Failure::Usage)?)?;
            Action::Start(prev.checked_add(1).ok_or(Failure::Usage)?)
        }
        ("finish-check", Some(n), Some(state), Some(proof)) => {
            let Some(status @ ("pass" | "fail")) = state.to_str() else {
                return Err(Failure::Usage);
            };
            Action::Finish(
                revision_number(n.to_str().ok_or(Failure::Usage)?)?,
                status,
                digest(proof.to_str().ok_or(Failure::Usage)?)?,
            )
        }
        _ => return Err(Failure::Usage),
    };
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        match action {
            Action::Read(history) => {
                check.read(db, history, &mut out)?;
                Ok(out.flush()?)
            }
            Action::Start(attempt) => {
                check.record(db, attempt - 1, None)?;
                writeln!(out, "{attempt}")
                    .and_then(|()| out.flush())
                    .map_err(Failure::CheckStarted)
            }
            Action::Finish(attempt, status, evidence) => {
                check.record(db, attempt, Some((status, evidence)))
            }
        }
    })
}
