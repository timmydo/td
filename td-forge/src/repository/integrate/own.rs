//! What an agent's key may read about the forge: DESIGN.md, "What an agent
//! may read".
use super::*;
use standing::{Mark, Place, Waiting};
use td_alloc::SmallText;
pub(in crate::repository) mod machines;
pub(super) mod news;
mod state;

/// The requests, with the project as the first argument.
pub(in crate::repository) const AGENT: &[&str] = &[
    "status",
    "approvals",
    "builders",
    "machines",
    "checks",
    "check-output",
    "landing-log",
    "reviews",
    "review-request",
    "families",
    "comment",
    "lift-hold",
    "news",
];

/// What the agent of a push that the owner accepted is told.
pub(super) const ACCEPTED: &str =
    "The owner accepted this push despite its review: push nothing for its findings, \
     a push ends that";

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

/// Where a branch stands: its number in the line or, if the owner's standing
/// approval does not put it there, a word. `-` is a branch without one.
fn place(mark: Option<&Mark>, line: &[Mark], out: &mut impl Write) -> io::Result<()> {
    let nth = |m: &Mark| matches!(m.place, Place::Nth(_));
    let stands = |b| line.iter().any(|m| m.ticket == Some(b) && nth(m));
    match mark {
        None => out.write_all(b" -"),
        Some(m) if m.place != Place::Out => write!(out, " {}", m.place),
        Some(m) if m.lacking() && m.below.is_none_or(stands) => out.write_all(b" review"),
        Some(_) => out.write_all(b" out"),
    }
}

/// What an approved branch waits for, as the end of a line.
fn waits(look: &order::Look, mark: &Mark, state: &str, out: &mut impl Write) -> io::Result<()> {
    match &mark.group {
        _ if matches!(state, "approved" | "overridden") => {
            write!(out, "The owner lands this version by hand")
        }
        _ if mark.consent.held => write!(out, "On hold until the owner releases it"),
        _ if look.paused => write!(out, "Automatic landing is paused"),
        _ if !look.allowed => write!(out, "Automatic landing is off"),
        _ if mark.wanting(state) == standing::PART => {
            write!(out, "The owner lands its first commits by hand")
        }
        Some(group) if !mark.gate.holds() => {
            let others = group.more.saturating_add(1);
            let (did, then) = match group.check.state {
                "pass" => (
                    "Passed",
                    mark.lack.map_or("; landing", standing::Lack::says),
                ),
                _ => ("Checked", ""),
            };
            let s = if others == 1 { "" } else { "s" };
            write!(
                out,
                "{did} together with {others} other approved PR{s}{then}"
            )
        }
        _ => match mark.wanting(state) {
            waits if waits.issue => write!(out, "{}", mark.gate.awaits),
            waits => write!(out, "{waits}"),
        },
    }
}

/// The line of `standing-approvals` on what an approved branch waits for, in
/// the words of its page.
pub(super) fn words(look: &order::Look, mark: &Mark, out: &mut impl Write) -> io::Result<()> {
    let mut items = look.queue.items.iter();
    let Some(item) = items.find(|i| i.name == mark.consent.topic) else {
        return Ok(());
    };
    out.write_all(b"waits ")?;
    waits(look, mark, review::status_of(item, Some(mark)).1, out)?;
    writeln!(out, "{}", accepted(item))
}

/// What a line on an approval says more of a push that the owner accepted.
fn accepted(item: &queue::Item) -> &'static str {
    if item.gate.accepted {
        "; the owner accepted it despite its review"
    } else {
        ""
    }
}

/// A branch that waits on a group has that check in place of its full one.
/// Why no check of it runs is a line of its own, as is what its landing
/// waits for once it is approved.
fn show(
    item: &queue::Item,
    look: &order::Look,
    asks: Option<&Waiting>,
    out: &mut impl Write,
) -> io::Result<()> {
    let mark = look.marks.iter().find(|m| m.consent.topic == item.name);
    write!(
        out,
        "{} {}:{} {}",
        item.name,
        item.revision,
        item.tip,
        item.state()
    )?;
    let checks = item.prepared.as_ref().map(|p| &p.checks);
    let group = mark.and_then(|m| m.group.as_ref());
    for check in [
        group.map(|g| &g.check).or(checks.map(|c| &c.full)),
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
    place(mark, &look.marks, out)?;
    writeln!(out, " {}", item.below().unwrap_or("-"))?;
    let awaits = &item.gate.awaits;
    let told = look.plan.tell(item.revision);
    // An approval's own line names the issue.
    let bare = awaits.holds() && mark.is_none();
    if bare {
        writeln!(out, "    {awaits}")?;
    }
    let after = |t: &order::Told| t.said == order::Said::Not(order::Why::After);
    if let Some(told) = told.filter(|t| !(bare && after(t))) {
        writeln!(out, "    {told}")?;
    }
    if let Some(own) = awaits.own() {
        writeln!(out, "    {own}")?;
    }
    if let Some(mark) = mark {
        out.write_all(if mark.consent.by_policy() {
            b"    approved by the policy: "
        } else {
            b"    approved: "
        })?;
        waits(look, mark, review::status_of(item, Some(mark)).1, out)?;
        writeln!(out)?;
    }
    if let Some(asks) = asks {
        writeln!(out, "    not approved: {asks}")?;
    }
    Ok(())
}

/// Why main's policy leaves an open PR without an approval to the owner.
fn asks(
    admission: &impl Reservations,
    path: &Path,
    item: &queue::Item,
    look: &order::Look,
) -> Result<Option<Waiting>, Failure> {
    let marked = look.marks.iter().any(|m| m.consent.topic == item.name);
    match item.prepared.as_ref() {
        Some(p) if !marked && review::offered(item) => Waiting::read(admission, path, &p.ticket),
        _ => Ok(None),
    }
}

/// Run an agent's request. It needs the access a push needs. What it reads
/// is the project's, as the branches are that the key may fetch.
pub(in crate::repository) fn agent<'a>(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    op: &str,
    mut args: impl Iterator<Item = &'a str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    enum Ask {
        Status,
        Approvals,
        Builders,
        Machines,
        Families,
        /// All branches, or those that the key may write.
        Checks(bool),
        Output([u8; 32]),
        Landed(u64),
    }
    check_name(actor)?;
    if op == "news" {
        return news::tell(admission, path, actor, args, out);
    }
    let ask = match (op, args.next(), args.next()) {
        ("status", None, None) => Ask::Status,
        ("approvals", None, None) => Ask::Approvals,
        ("builders", None, None) => Ask::Builders,
        ("machines", None, None) => Ask::Machines,
        ("families", None, None) => Ask::Families,
        ("checks", None, None) => Ask::Checks(false),
        ("checks", Some("all"), None) => Ask::Checks(true),
        ("check-output", Some(job), None) => Ask::Output(checks::digest(job)?),
        ("landing-log", None, None) => Ask::Landed(0),
        ("landing-log", Some(after), None) => Ask::Landed(previous_number(after)?),
        ("reviews", Some(topic), before) if args.next().is_none() => {
            let agent = Some(actor);
            return opinion::show(admission, path, agent, topic, before, out);
        }
        ("comment", Some(topic), hold @ (None | Some("hold"))) if args.next().is_none() => {
            let hold = hold.is_some();
            return opinion::remarks::agent(admission, path, actor, (topic, hold), out);
        }
        ("lift-hold", Some(topic), None) => {
            return opinion::remarks::lift_own(admission, path, actor, topic);
        }
        ("review-request", Some(topic), None) => {
            return opinion::wanted::request(admission, path, Some(actor), topic, out);
        }
        _ => return Err(Failure::Usage),
    };
    // Nothing is sent while a snapshot is held: a slow reader would pin it.
    // A job that is unknown or unfinished gets one answer.
    let (grant, report) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (grant, _) = ssh::authorized(db, admission, actor, format)?;
            let Ask::Output(job) = ask else {
                return Ok((grant, None));
            };
            let digest = ready::report_digest(db, &job)?.ok_or(Failure::MissingReport)?;
            Ok((grant, Some((objects, job, digest))))
        })
    })?;
    match ask {
        Ask::Status => return state::status(admission, path, out),
        Ask::Approvals => return state::approvals(admission, path, out),
        Ask::Builders => return state::builders(admission, path, out),
        Ask::Machines => return machines::print(admission, path, out),
        Ask::Families => return opinion::family::show(admission, path, out),
        Ask::Landed(after) => {
            writeln!(
                out,
                "# generation ticket branch push:tip source-base through against result \
                 tree context attempt evidence [result-attempt result-evidence] review approved-by"
            )?;
            writeln!(
                out,
                "# generation id branch set-main forward|rewrite by against result at-ms reason"
            )?;
            return land::history(admission, path, after, out);
        }
        Ask::Checks(all) => {
            let mut look = order::Look::new(admission, path)?;
            look.plan.short = pool::short_of_room(admission, path)?.first().copied();
            if let Some(waiting) = restart::waiting() {
                writeln!(out, "{waiting}")?;
            }
            writeln!(
                out,
                "# branch push:tip state full full-job result result-job place after"
            )?;
            let shown = |item: &&queue::Item| all || receive::covers(&grant, &item.name);
            let news = connect(|db| db.snapshot(|db| opinion::remarks::all_news(admission, db)))?;
            for item in look.queue.items.iter().filter(shown) {
                let asks = asks(admission, path, item, &look)?;
                show(item, &look, asks.as_ref(), &mut out)?;
                if let Some((_, news)) = news.iter().find(|(n, _)| *n == item.revision) {
                    writeln!(out, "    {news}")?;
                }
                if let Some(who) = item.gate.held {
                    let who = match who {
                        opinion::Holder::Owner => "The owner",
                        opinion::Holder::Agent => "An agent",
                    };
                    writeln!(out, "    {who} holds this push until it is fixed")?;
                }
                let marked = look.marks.iter().any(|m| m.consent.topic == item.name);
                // An approval's own line says so.
                if let Some(lacks) = item.gate.lacks().filter(|_| !marked) {
                    writeln!(out, "    Not reviewed enough{lacks}")?;
                }
                if item.gate.accepted {
                    writeln!(out, "    {ACCEPTED}")?;
                }
            }
            return Ok(out.flush()?);
        }
        Ask::Output(_) => {}
    }
    let (objects, job, digest) = report.ok_or_else(invalid)?;
    let data = ready::load_report(admission, &objects, &job, &digest)?;
    let record = ready::Record::parse(&data)?;
    let [branch, pin, ..] = record.request.selection;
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
    last_outputs(&ready::failed_steps(admission, record.manifest)?, &mut out)?;
    Ok(out.flush()?)
}

/// What each step that failed wrote last, where the report has it.
fn last_outputs(steps: &[ready::Failed<'_>], out: &mut impl Write) -> io::Result<()> {
    for step in steps {
        let Some(said) = step.said() else {
            continue;
        };
        let rule = "================";
        writeln!(
            out,
            "\n{rule} Last output of {}: {} {rule}",
            step.kind, step.name
        )?;
        for c in said {
            escaped(c.encode_utf8(&mut [0; 4]).as_bytes(), out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::ready;

    /// Submitted code can write the manifest.
    #[test]
    fn a_failed_step_s_last_output_is_printed_once() {
        let step = "gate\tg\tfail\t-\t1\t-\tthis\n";
        let said = |text: &str| format!("said\tgate\tg\t{}\n", text.repeat(1024));
        let hostile = [
            step.repeat((4 << 20) / step.len()) + &said("\\u{fffd}"),
            step.to_owned() + &said("\\u{fffd}").repeat(511),
            (0..60_000)
                .map(|i| format!("gate\t{i}\tfail\t-\t1\t-\tthis\nsaid\tgate\t{i}\t\\u{{fffd}}\n"))
                .collect(),
        ];
        for manifest in hostile {
            let ((out, steps), work) = ready::counted::during(|| {
                let alloc = td_alloc::Alloc::UNLIMITED;
                let steps = ready::failed_steps(&alloc, manifest.as_bytes())
                    .ok()
                    .unwrap();
                let mut out = Vec::new();
                super::last_outputs(&steps, &mut out).unwrap();
                (out, steps.len())
            });
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.matches("Last output of").count(), steps);
            assert!(out.len() < 2 * (4 << 20), "{}", out.len());
            assert!(work < 3 * (4 << 20), "{work}");
        }
    }

    #[test]
    fn output_cannot_reach_a_terminal_as_control_codes() {
        let mut out = Vec::new();
        super::escaped(b"a\tb\n\x1b[2Jc\r\n\xc2\x9b\x7f~", &mut out).unwrap();
        assert_eq!(out, b"a\tb\n\\x1b[2Jc\\x0d\n\\xc2\\x9b\\x7f~");
    }
}
