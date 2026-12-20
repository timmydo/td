//! A task belongs to one grant, never to the next owner of its name.
use super::*;

pub(in crate::repository) fn note(s: &str, limit: usize) -> Result<&str, Failure> {
    let forbidden = |c: char| {
        c.is_control()
            || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    };
    if s.trim().is_empty() || s.len() > limit || s.chars().any(forbidden) {
        return Err(Failure::Usage);
    }
    Ok(s)
}

pub(in crate::repository) fn stdin(buf: &mut [u8]) -> Result<&str, Failure> {
    let len = buf.len();
    let mut dst = &mut buf[..];
    io::copy(&mut io::stdin().lock().take(len as u64), &mut dst)?;
    let used = len - dst.len();
    let value =
        std::str::from_utf8(buf.get(..used).ok_or(Failure::Usage)?).map_err(|_| Failure::Usage)?;
    note(
        value.strip_suffix('\n').unwrap_or(value),
        buf.len().saturating_sub(2),
    )
}

pub(super) fn read(
    db: &mut Db<'_>,
    name: &str,
    version: u64,
    mut out: impl Write,
    missing: Failure,
) -> Result<(), Failure> {
    let mut found = false;
    db.query(
        "task",
        &[Arg::Value(Text(name)), Arg::Value(Uint(version))],
        |row| {
            writeln!(
                out,
                "{name} {version} {} {} {} {} {}\n{}",
                text(&row, 0)?,
                text(&row, 1)?,
                text(&row, 2)?,
                text(&row, 3)?,
                text(&row, 4)?,
                text(&row, 5)?
            )?;
            found = true;
            Ok(())
        },
    )?;
    if !found {
        return Err(missing);
    }
    Ok(out.flush()?)
}

pub(super) fn run(
    op: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let (Some(name), Some(grant)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let name = arg(&name)?;
    integrate::check_name(name)?;
    if op == "task" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let version = revision_number(arg(&grant)?)?;
        return connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                current(db)?;
                read(db, name, version, out, Failure::MissingTask)
            })
        });
    }
    let (Some(start), Some(builder), Some(workspace), Some(session), None) = (
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let (version, epoch) = parse_grant(arg(&grant)?)?;
    let (start, builder, workspace, session) = (
        arg(&start)?,
        arg(&builder)?,
        arg(&workspace)?,
        arg(&session)?,
    );
    if op != "assign-task"
        || session.len() > 32
        || (Id::from_hex(Format::Sha1, start).is_none()
            && Id::from_hex(Format::Sha256, start).is_none())
    {
        return Err(Failure::Usage);
    }
    for label in [builder, workspace, session] {
        integrate::check_name(label)?;
    }
    let mut buf = [0; 514];
    let instructions = stdin(&mut buf)?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        // A task's pushes are its key's pushes. Under a prefix grant they
        // would be every branch the key writes, so a task takes a key
        // granted one branch. The version pins the grant read here.
        let mut prefix = false;
        db.query("agent", &[Arg::Value(Text(name))], |row| {
            if number(&row, 0)? == version {
                prefix = text(&row, 1)?.ends_with('/');
            }
            Ok(())
        })?;
        if prefix {
            return Err(Failure::PrefixTask);
        }
        if db.ready.store_epoch != epoch
            || !db.txn(&[CallIn {
                statement: db.statement("assign_task")?,
                args: &[
                    Arg::Value(Text(name)),
                    Arg::Value(Uint(version)),
                    Arg::Value(Bytes(&epoch)),
                    Arg::Value(Text(start)),
                    Arg::Value(Text(builder)),
                    Arg::Value(Text(workspace)),
                    Arg::Value(Text(session)),
                    Arg::Value(Text(instructions)),
                ],
            }])?
        {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}
