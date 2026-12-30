//! Trusted operator check evidence, scoped to one received revision.
use super::*;

// A missing observation must never block a check or a verdict.
pub(super) fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| d.as_millis().try_into().ok())
        .unwrap_or(0)
}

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
            let revision = Arg::Value(Uint(self.pin.revision));
            let context = Arg::Value(Bytes(&self.context));
            if !history {
                self.pin.require_active(db)?;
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
    if args.next().is_some() {
        return Err(Failure::Usage);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        check.read(db, command == "check-log", &mut out)?;
        Ok(out.flush()?)
    })
}
