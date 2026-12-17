//! Only released sets are readable by the grant that pushed the revision.
use super::*;

fn print(db: &mut Db<'_>, ticket: &[u8; 32], out: &mut impl Write) -> Result<(), Failure> {
    db.query("comments", &[Arg::Value(Bytes(ticket))], |row| {
        let Some(Bytes(path)) = row.get(4) else {
            return Err(invalid().into());
        };
        write!(
            out,
            "comment {} {} {} {} {} {} ",
            number(&row, 0)?,
            number(&row, 2)?,
            number(&row, 3)?,
            text(&row, 5)?,
            number(&row, 7)?,
            text(&row, 6)?
        )?;
        for &byte in path {
            for escaped in std::ascii::escape_default(byte) {
                out.write_all(&[escaped])?;
            }
        }
        writeln!(out, "\n  {}", text(&row, 8)?)?;
        Ok(())
    })
}

pub(in crate::repository) fn inspect(
    path: &Path,
    ticket: &[u8; 32],
    mut out: impl Write,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut known = false;
            db.query("ticket", &[Arg::Value(Bytes(ticket))], |_| {
                known = true;
                Ok(())
            })?;
            if !known {
                return Err(Failure::MissingCandidate);
            }
            let mut sent = None;
            db.query("comment_delivery", &[Arg::Value(Bytes(ticket))], |row| {
                sent = Some(number(&row, 0)?);
                Ok(())
            })?;
            match sent {
                Some(n) => writeln!(out, "sent {n}")?,
                None => writeln!(out, "private")?,
            }
            print(db, ticket, &mut out)
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn read(
    db: &mut Db<'_>,
    actor: &str,
    version: u64,
    delivery: Option<u64>,
    expected_ticket: Option<[u8; 32]>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut ticket = None;
    let args = [
        Arg::Value(Text(actor)),
        Arg::Value(Uint(version)),
        Arg::Value(Uint(delivery.unwrap_or(u64::MAX))),
    ];
    db.query("task_feedback", &args, |row| {
        let n = number(&row, 1)?;
        if delivery.is_some_and(|expected| expected != n) {
            return Err(Failure::AccessDenied);
        }
        let key = bytes::<32>(&row, 0)?;
        if expected_ticket.is_some_and(|expected| expected != key) {
            return Err(Failure::AccessDenied);
        }
        ticket = Some(key);
        writeln!(
            out,
            "changes {n} {} {}:{} {} {}",
            Id::Sha256(key),
            number(&row, 2)?,
            text(&row, 3)?,
            text(&row, 4)?,
            text(&row, 5)?
        )?;
        Ok(())
    })?;
    if let Some(ticket) = ticket {
        print(db, &ticket, &mut out)?;
    } else if delivery.is_some() {
        return Err(Failure::AccessDenied);
    } else {
        writeln!(out, "none")?;
    }
    Ok(out.flush()?)
}
