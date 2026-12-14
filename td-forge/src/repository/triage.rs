//! Local review decisions and a consistent view of the current topics.
use super::*;

pub(crate) fn list(path: &Path, context: &str, mut out: impl Write) -> Result<(), Failure> {
    let context = checks::digest(context)?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            current(db)?;
            let mut count = 0;
            db.query("triage", &[Arg::Value(Bytes(&context))], |row| {
                if count == refs::MAX_BRANCHES {
                    return Err(refs::Error::Limit.into());
                }
                count += 1;
                use Value::Bool;
                let status = match (row.get(5), row.get(6), row.get(7)) {
                    (Some(Bool(true)), Some(Bool(false)), Some(Bool(false))) => "pass",
                    (Some(Bool(false)), Some(Bool(true)), Some(Bool(false))) => "fail",
                    (Some(Bool(false)), Some(Bool(false)), Some(Bool(true))) => "running",
                    (Some(Bool(false)), Some(Bool(false)), Some(Bool(false))) => "unchecked",
                    _ => return Err(invalid().into()),
                };
                writeln!(
                    out,
                    "{} {} {} {} {} {}",
                    number(&row, 0)?,
                    text(&row, 1)?,
                    text(&row, 2)?,
                    number(&row, 3)?,
                    text(&row, 4)?,
                    status
                )?;
                Ok(())
            })
        })
    })?;
    Ok(out.flush()?)
}

pub(crate) fn mark(path: &Path, pin: Pin<'_>, previous: &str, state: &str) -> Result<(), Failure> {
    let previous = previous_number(previous)?;
    if previous == u64::MAX || !matches!(state, "pending" | "deferred" | "changes" | "rejected") {
        return Err(Failure::Usage);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let statement = db.statement("mark_review")?;
        let args = [
            Arg::Value(Text(pin.name)),
            Arg::Value(Uint(pin.revision)),
            Arg::Value(Text(pin.tip)),
            Arg::Value(Uint(previous)),
            Arg::Value(Text(state)),
        ];
        if !db.txn(&[CallIn {
            statement,
            args: &args,
        }])? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}

pub(crate) fn log(path: &Path, pin: Pin<'_>, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                let args = [Arg::Value(Uint(pin.revision)), Arg::Value(Uint(after))];
                db.query("review_history", &args, |row| {
                    after = number(&row, 0)?;
                    count += 1;
                    writeln!(out, "{after} {}", text(&row, 1)?)?;
                    Ok(())
                })?;
                if count < 64 {
                    return Ok(());
                }
            }
        })
    })?;
    Ok(out.flush()?)
}
