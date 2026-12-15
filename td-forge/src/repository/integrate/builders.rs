//! Operator-owned builder policy. Only the forge chooses a slot's identity.
use super::*;

pub(super) struct Settings<'a> {
    pub name: &'a str,
    pub previous: u64,
    pub priority: u64,
    pub capacity: u64,
}

impl<'a> Settings<'a> {
    pub fn parse(
        name: &'a str,
        previous: &str,
        priority: &str,
        capacity: &str,
    ) -> Result<Self, Failure> {
        mirror::check_name(name)?;
        let previous = previous_number(previous)?;
        let priority = previous_number(priority)?;
        let capacity = previous_number(capacity)?;
        if priority > 65535 || capacity > 16 || previous == u64::MAX {
            return Err(Failure::Usage);
        }
        Ok(Self {
            name,
            previous,
            priority,
            capacity,
        })
    }

    pub fn configure(
        &self,
        path: &Path,
        actor: &str,
        verify: impl FnOnce(&Db<'_>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        locked(path, |db, _| {
            verify(db)?;
            self.apply(db, actor)
        })
    }

    fn apply(&self, db: &mut Db<'_>, actor: &str) -> Result<(), Failure> {
        let mut ordinal = None;
        let mut count = 0;
        db.query("builders", &[], |r| {
            count += 1;
            if text(&r, 0)? == self.name {
                ordinal = Some(number(&r, 1)?);
            }
            Ok(())
        })?;
        if self.previous != 0 && ordinal.is_none() {
            return Err(refs::Error::Stale.into());
        }
        let ordinal = ordinal.unwrap_or(count + 1);
        if ordinal > 64 {
            return Err(refs::Error::Limit.into());
        }
        apply(
            db,
            "configure_builder",
            &[
                Arg::Value(Text(self.name)),
                Arg::Value(Uint(ordinal)),
                Arg::Value(Uint(self.previous)),
                Arg::Value(Uint(self.priority)),
                Arg::Value(Uint(self.capacity)),
                Arg::Value(Text(actor)),
            ],
        )
    }
}

pub(super) fn locked<T>(
    path: &Path,
    action: impl FnOnce(&mut Db<'_>, &File) -> Result<T, Failure>,
) -> Result<T, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let root = directory(path)?;
        root.lock()?;
        action(db, &root)
    })
}

pub(super) fn run(
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if command == "set-builder" {
        let (Some(name), Some(prior), Some(priority), Some(capacity), None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(Failure::Usage);
        };
        let edit = Settings::parse(arg(&name)?, arg(&prior)?, arg(&priority)?, arg(&capacity)?)?;
        return edit.configure(path, "operator", |_| Ok(()));
    }
    if command == "job-builder" {
        let (Some(id), None) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let id = checks::digest(arg(&id)?)?;
        return connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                current(db)?;
                db.query("job_builder", &[Arg::Value(Bytes(&id))], |r| {
                    Ok(writeln!(
                        out,
                        "{} {} {}",
                        text(&r, 0)?,
                        number(&r, 1)?,
                        number(&r, 2)?
                    )?)
                })
            })?;
            Ok(out.flush()?)
        });
    }
    let first = args.next();
    let log = if command == "builder-log" {
        let name = first.as_ref().ok_or(Failure::Usage)?;
        let name = arg(name)?;
        mirror::check_name(name)?;
        let after = match (args.next(), args.next()) {
            (None, None) => 0,
            (Some(raw), None) => previous_number(arg(&raw)?)?,
            _ => return Err(Failure::Usage),
        };
        Some((name, after))
    } else if first.is_none() {
        None
    } else {
        return Err(Failure::Usage);
    };
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            current(db)?;
            if let Some((name, after)) = log {
                db.query(
                    "builder_log",
                    &[Arg::Value(Text(name)), Arg::Value(Uint(after))],
                    |r| {
                        Ok(writeln!(
                            out,
                            "{} {} {} {}",
                            number(&r, 0)?,
                            number(&r, 1)?,
                            number(&r, 2)?,
                            text(&r, 3)?
                        )?)
                    },
                )?;
            } else {
                db.query("builders", &[], |r| {
                    Ok(writeln!(
                        out,
                        "{} {} {} {} {}",
                        text(&r, 0)?,
                        number(&r, 2)?,
                        number(&r, 3)?,
                        number(&r, 4)?,
                        text(&r, 6)?
                    )?)
                })?;
            }
            Ok(())
        })?;
        Ok(out.flush()?)
    })
}
