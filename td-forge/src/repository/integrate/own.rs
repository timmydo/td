//! What an agent's key may read about the checks and reviews of the
//! branches it writes.
use super::*;

/// The requests, with the project as the first argument.
pub(in crate::repository) const AGENT: &[&str] =
    &["checks", "check-output", "reviews", "review-request"];

/// Printable ASCII, tabs and line feeds stay. Submitted code chose the rest.
fn plain(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b' '..=b'~')
}

fn escaped(text: &[u8], out: &mut impl Write) -> io::Result<()> {
    for run in text.chunk_by(|a, b| plain(*a) == plain(*b)) {
        if run.first().is_some_and(|b| plain(*b)) {
            out.write_all(run)?;
            continue;
        }
        for byte in run {
            write!(out, "\\x{byte:02x}")?;
        }
    }
    Ok(())
}

/// A branch that waits on a group has that check in place of its full one.
/// Why no check of it runs is a line of its own.
fn show(
    item: &queue::Item,
    place: standing::Place,
    group: Option<&Check>,
    said: Option<order::Said>,
    out: &mut impl Write,
) -> io::Result<()> {
    write!(
        out,
        "{} {}:{} {}",
        item.name,
        item.revision,
        item.tip,
        item.state()
    )?;
    let checks = item.prepared.as_ref().map(|p| &p.checks);
    for check in [
        group.or(checks.map(|c| &c.full)),
        checks.and_then(|c| c.record.as_ref()),
    ] {
        match check {
            None => out.write_all(b" - -")?,
            Some(check) => {
                write!(out, " {} ", check.state)?;
                match check.job {
                    Some(job) => write!(out, "{}", Id::Sha256(job))?,
                    None => out.write_all(b"-")?,
                }
            }
        }
    }
    writeln!(out, " {place} {}", item.below().unwrap_or("-"))?;
    match said {
        Some(said) => writeln!(out, "    {said}"),
        None => Ok(()),
    }
}

/// Run an agent's request. It needs the access a push needs, and covers
/// the branches that access lets it write.
pub(in crate::repository) fn agent<'a>(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    op: &str,
    mut args: impl Iterator<Item = &'a str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    check_name(actor)?;
    let job = match (op, args.next(), args.next()) {
        ("checks", None, None) => None,
        ("check-output", Some(job), None) => Some(checks::digest(job)?),
        ("reviews", Some(topic), None) => {
            return opinion::show(admission, path, Some(actor), topic, out);
        }
        ("review-request", Some(topic), None) => {
            return opinion::wanted::request(admission, path, Some(actor), topic, out);
        }
        _ => return Err(Failure::Usage),
    };
    let (mut items, mut line) = (Vec::new(), Vec::new());
    // Nothing is sent while the snapshot is held: a slow reader would pin it.
    // A job that is unknown, unfinished or another branch's gets one answer.
    let (grant, report) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (grant, _) = ssh::authorized(db, admission, actor, format)?;
            let Some(job) = job else {
                items = queue::read(admission, db, |name| receive::covers(&grant, name))?;
                if !items.is_empty() {
                    line = standing::line(admission, db)?;
                    group::tell(admission, db, &mut line)?;
                }
                return Ok((grant, None));
            };
            let digest = ready::report_digest(db, &job)?.ok_or(Failure::MissingReport)?;
            let group = group::of_job(admission, db, &job)?;
            Ok((grant, Some((objects, job, digest, group))))
        })
    })?;
    let Some((objects, job, digest, group)) = report else {
        let plan = match items.is_empty() {
            true => None,
            false => Some(order::Look::new(admission, path)?.plan),
        };
        if let Some(waiting) = restart::waiting() {
            writeln!(out, "{waiting}")?;
        }
        for item in &items {
            let mark = line.iter().find(|m| m.consent.topic == item.name);
            let place = mark.map_or(standing::Place::Out, |m| m.place);
            let group = mark.and_then(|m| m.group.as_ref());
            let said = plan.as_ref().and_then(|p| p.say(item.revision));
            show(item, place, group.map(|g| &g.check), said, &mut out)?;
        }
        return Ok(out.flush()?);
    };
    let data = ready::load_report(admission, &objects, &job, &digest)?;
    let record = ready::Record::parse(&data)?;
    let [branch, pin, ..] = record.request.selection;
    let mut names = std::iter::once(branch).chain(group.iter().map(|m| m.topic.as_str()));
    if !names.any(|name| receive::covers(&grant, name)) {
        return Err(Failure::MissingReport);
    }
    let stage = match record.request.prior {
        Some(_) => "record",
        None => "full",
    };
    writeln!(
        out,
        "{} {stage} {branch} {pin} {} {}",
        record.verdict,
        record.log.len(),
        record.length
    )?;
    escaped(record.log, &mut out)?;
    Ok(out.flush()?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn output_cannot_reach_a_terminal_as_control_codes() {
        let mut out = Vec::new();
        super::escaped(b"a\tb\n\x1b[2Jc\r\n\xc2\x9b\x7f~", &mut out).unwrap();
        assert_eq!(out, b"a\tb\n\\x1b[2Jc\\x0d\n\\xc2\\x9b\\x7f~");
    }
}
