//! Read a ticket after it has left the actionable queue.
use super::*;
use td_alloc::SmallText;

/// The persistent note for a ticket the owner exempted from checks.
pub(super) fn waiver(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
) -> Result<(), Failure> {
    overrides::read(db, token, |_, actor, reason, at_ms| {
        page.text(r#"<p class="overview" id="override"><strong>Checks overridden:</strong> "#)?;
        page.review_text(reason.as_bytes(), true)?;
        page.text(" (by ")?;
        page.escape(actor.as_bytes(), false)?;
        page.markup(format_args!(", {})</p>", overrides::Utc(at_ms)))?;
        Ok(())
    })
}

pub(super) fn related(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    live: bool,
) -> Result<(), Failure> {
    let mut position = None;
    db.query("ticket_position", &[Arg::Value(Bytes(token))], |row| {
        let topic = td_alloc::string_in(page.admission, text(&row, 0)?)
            .map_err(|_| refs::Error::Allocation)?;
        position = Some((topic, number(&row, 1)?, number(&row, 2)?));
        Ok(())
    })?;
    let (topic, revision, sequence) = position.ok_or_else(invalid)?;
    let branch = [Arg::Value(Text(&topic)), Arg::Value(Uint(revision))];
    let plan = [Arg::Value(Uint(revision)), Arg::Value(Uint(sequence))];
    let newest = [Arg::Value(Text(&topic))];
    let mut any = false;
    let mut later_plan = None;
    let mut later_revision = None;
    for (query, label, args, history_only) in [
        (
            "earlier_revision",
            "Previous push",
            branch.as_slice(),
            false,
        ),
        (
            "earlier_plan",
            "Previous preparation",
            plan.as_slice(),
            false,
        ),
        ("later_plan", "Next preparation", plan.as_slice(), true),
        ("later_revision", "Next push", branch.as_slice(), true),
        (
            "newest_ticket",
            "Latest preparation",
            newest.as_slice(),
            true,
        ),
    ] {
        if live && history_only {
            continue;
        }
        db.query(query, args, |row| {
            let other = bytes::<32>(&row, 0)?;
            if &other == token || Some(other) == later_plan || Some(other) == later_revision {
                return Ok(());
            }
            if query == "later_plan" {
                later_plan = Some(other);
            } else if query == "later_revision" {
                later_revision = Some(other);
            }
            if !any {
                page.text(r#"<h2>Same branch</h2><nav class="groups" aria-label="Related decision history">"#)?;
                any = true;
            }
            let key = Id::Sha256(other);
            page.markup(format_args!(r#"<a href="?history={key}">{label} <small>"#))?;
            short_hex(page, text(&row, 3)?)?;
            page.markup(format_args!(
                " · prepared {}</small></a>",
                overrides::Utc(number(&row, 4)?)
            ))?;
            Ok(())
        })?;
    }
    if any {
        page.text("</nav>")?;
    }
    Ok(())
}

/// Lets a phone show a refusal in its own size of text.
const FIT: &str = r#"<meta name="viewport" content="width=device-width,initial-scale=1">"#;

pub(super) fn problem(
    out: impl Write,
    status: &str,
    message: &str,
    key: Target,
) -> Result<(), Failure> {
    let mut buf = [0; 1024];
    let queue = "<a href=\"?\">Queue</a>";
    let body = match key {
        Target::Ticket(key) => format_into(
            &mut buf,
            format_args!(
                "{FIT}{message} <a href=\"?pr={key}\">Review the changes</a> &middot; <a href=\"?history={key}\">Decision history</a> &middot; {queue}"
            ),
        ),
        Target::Notice(text, Some(key)) => format_into(
            &mut buf,
            format_args!(
                "{FIT}{text} <a href=\"?history={key}\">Decision history</a> &middot; {queue}"
            ),
        ),
        Target::Notice(text, None) => format_into(&mut buf, format_args!("{FIT}{text} {queue}")),
        Target::Queue | Target::Builders => {
            format_into(&mut buf, format_args!("{FIT}Review unavailable. {queue}"))
        }
    }
    .map_err(|_| invalid())?;
    respond(out, status, body.as_bytes())
}

fn evidence(page: &mut Page<'_, impl Reservations>, name: &str, pass: Pass) -> Render {
    page.markup(format_args!(
        "<details><summary>{name} evidence</summary>Attempt {}<br><code>{}</code></details>",
        pass.attempt,
        Id::Sha256(pass.evidence)
    ))
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    query: &str,
) -> Result<(), Failure> {
    let (ticket, through) = match query.split_once("&through=") {
        Some((ticket, n)) => (ticket, revision_number(n)?),
        None => (query, u64::MAX),
    };
    let token = checks::digest(ticket)?;
    let (objects, list, talk) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            render(db, page, path, &token, through)?;
            let lease = stack::lease(db, &token)?;
            let (topic, revision) = (lease.topic.as_str(), lease.revision);
            let list = opinion::read(page.admission, db, revision)?;
            let from = opinion::remarks::At::push(revision);
            let (format, _) = current(db)?;
            let topic = (format, topic);
            let talk = talk::Talk::load(page.admission, db, topic, from, talk::Of::History)?;
            Ok((objects, list, talk))
        })
    })?;
    opinions::history(page, &objects, &list)?;
    Ok(talk::section(page, &objects, &talk, false)?)
}

fn render(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    token: &[u8; 32],
    through: u64,
) -> Result<(), Failure> {
    let lease = stack::lease(db, token)?;
    let (revision, context) = (lease.revision, lease.context);
    let args = [Arg::Value(Bytes(token))];
    page.text("<h1>Decision history</h1>")?;
    let push = push_number(page.admission, db, token)?;
    let mut result = None;
    db.query("ticket", &args, |row| {
        let proposed = text(&row, 4)?;
        result = [Format::Sha1, Format::Sha256]
            .into_iter()
            .find_map(|f| Id::from_hex(f, proposed));
        page.text("<h2>")?;
        branch(page, text(&row, 0)?)?;
        page.text("</h2><p>")?;
        short_hex(page, text(&row, 1)?)?;
        if let Some(n) = push {
            page.markup(format_args!(" &middot; {} push", Nth(n)))?;
        }
        page.text("</p><details><summary>Push details</summary><dl>")?;
        for (n, name) in [
            (0, "Branch"),
            (1, "Submitted tip"),
            (2, "Through"),
            (3, "Previous main"),
            (4, "Proposed result"),
        ] {
            page.markup(format_args!("<dt>{name}</dt><dd><code>"))?;
            page.review_text(text(&row, n)?.as_bytes(), false)?;
            page.text("</code></dd>")?;
        }
        page.markup(format_args!(
            "<dt>PR</dt><dd><code>{}</code></dd></dl></details>",
            Id::Sha256(*token)
        ))?;
        Ok(())
    })?;
    related(db, page, token, false)?;
    let (_, sent) = feedback::list(db, page, token, false)?;
    task(db, page, revision, token, sent)?;
    let checks = lease.checks(db, token)?;
    let state = lease_state(db, token, &lease, &checks)?;
    // At most an approval and a landing, or one disposition.
    let mut decisions: [Option<Decision>; 2] = [None, None];
    let mut count = 0;
    db.query("web_history", &args, |row| {
        let (label, closes) = match text(&row, 1)? {
            "approve" => ("Approved", false),
            "land" => ("Landed on main", false),
            name @ ("deferred" | "changes" | "rejected") => (label(name), true),
            _ => return Err(invalid().into()),
        };
        let actor = SmallText::copy(text(&row, 2)?).ok_or_else(invalid)?;
        *decisions.get_mut(count).ok_or_else(invalid)? = Some(Decision {
            label,
            closes,
            actor,
        });
        count += 1;
        Ok(())
    })?;
    let mut grouped = false;
    // Say the outcome here: a decision's POST redirects to this page.
    if state == "landed" {
        let result = result.ok_or_else(invalid)?;
        let waived = checks
            .approval
            .as_ref()
            .is_some_and(|a| a.full == Pass::NONE);
        let how = if waived {
            "Landed on main without checks"
        } else {
            "Landed on main"
        };
        if !automatic::landed(db, page, token)? {
            page.markup(format_args!(
                "<p class=\"overview\"><strong>{how}</strong> as "
            ))?;
        }
        short(page, result)?;
        page.text(".")?;
        page.text(opinions::landed(db, token)?)?;
        let group = automatic::checked(db, page, token)?;
        page.markup(format_args!(
            "</p><details><summary>Commit ID</summary><code>{result}</code></details>"
        ))?;
        grouped = group.is_some();
        match &group {
            Some((state, Some(first))) => again::tell(page, first, state)?,
            Some(_) => {}
            None => alone(db, page, revision, token, &context, &checks.full)?,
        }
    } else if state == "stale" {
        match decisions.iter().flatten().find(|d| d.closes) {
            Some(d) => page.markup(format_args!(
                "<p class=\"overview\"><strong>{}</strong>. This PR did not land.</p>",
                d.label
            ))?,
            None => page.text("<p>No longer eligible. This PR did not land.</p>")?,
        }
    } else {
        page.markup(format_args!(
            "<p><a href=\"?pr={}\">Current review</a></p>",
            Id::Sha256(*token)
        ))?;
        let candidate = policy(db)?.is_some_and(|p| matches!(p.scope, Scope::Candidate));
        let (mark, landing) = marked(page.admission, db, path, lease.topic.as_str(), token)?;
        let mark = (mark.as_ref(), landing);
        landing_badge(page, state, candidate, Some(token), Some(&checks), mark)?;
    }
    if matches!(state, "landed" | "stale") {
        page.markup(format_args!(
            r#"<p><a href="?push={revision}">Review the changes</a></p>"#
        ))?;
    }
    waiver(db, page, token)?;
    let stood = automatic::history(db, page, token)?;
    jobs(db, page, revision, token, &context, &checks, through)?;
    page.text("<h2>Approval record</h2>")?;
    if checks
        .approval
        .as_ref()
        .is_some_and(|a| a.full == Pass::NONE)
    {
        page.text("<p>Approved without check results, under the override above.</p>")?;
    } else if let Some(a) = checks.approval {
        page.text("<p>Approved using these check results.</p>")?;
        let (format, _) = super::current(db)?;
        evidence(page, "Full check", a.full)?;
        // The group's check is linked above.
        if !grouped {
            origin::show(
                page,
                token,
                origin::read(
                    page.admission,
                    db,
                    format,
                    revision,
                    &context,
                    a.full.attempt,
                )?,
                true,
            )?;
        }
        if let Some(r) = a.record.filter(|_| !grouped) {
            evidence(page, "Result check", r)?;
            origin::show(
                page,
                token,
                origin::read(page.admission, db, format, revision, token, r.attempt)?,
                true,
            )?;
        }
    } else {
        page.text("<p>No approval recorded.</p>")?;
    }
    page.text("<h2>Browser decisions</h2>")?;
    for d in decisions.iter().flatten() {
        page.markup(format_args!("<article><strong>{}</strong><span>", d.label))?;
        page.escape(d.actor.as_bytes(), false)?;
        page.text("</span></article>")?;
    }
    if count == 0 {
        page.text(if stood {
            "<p>None but the approvals to land when ready above.</p>"
        } else {
            "<p>No browser decisions.</p>"
        })?;
    }
    page.text("<p>CLI actions have no browser identity.</p>")?;
    Ok(())
}

/// What failed first in a check that this branch landed on by itself: its own,
/// or the one on the main it landed on.
fn alone(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    revision: u64,
    token: &[u8; 32],
    context: &[u8; 32],
    full: &Check,
) -> Result<(), Failure> {
    // An override may stand for a check that never passed.
    if full.state != "pass" {
        return Ok(());
    }
    if let Some(first) = second::First::of(page.admission, db, revision, context, full)? {
        again::tell(page, &first, full.state)?;
    }
    let main = second::First::on_main(page.admission, db, revision, (token, context), full)?;
    if let Some((first, state)) = main {
        again::tell(page, &first, state)?;
    }
    Ok(())
}

/// One browser action on a PR, read before the page says its outcome.
struct Decision {
    label: &'static str,
    // A disposition, which closes the submission.
    closes: bool,
    actor: SmallText<64>,
}

fn jobs(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    revision: u64,
    token: &[u8; 32],
    context: &[u8; 32],
    checks: &Checks,
    through: u64,
) -> Result<(), Failure> {
    let latest = checks
        .full
        .attempt
        .max(checks.record.as_ref().map_or(0, |r| r.attempt));
    // A first-attempt approval shows its pass above, but an override
    // approval binds none: keep its canceled jobs visible.
    let passed = checks
        .approval
        .as_ref()
        .is_some_and(|a| a.full != Pass::NONE);
    if latest == 0 || (latest == 1 && passed) {
        return Ok(());
    }
    let ticket = Id::Sha256(*token);
    // A 32-attempt interval fits one job_log query per stage, even after manual retries.
    let last = latest.min(through);
    let after = last.saturating_sub(32);
    let mut shown = false;
    for key in [Some(context), checks.record.as_ref().map(|_| token)]
        .into_iter()
        .flatten()
    {
        db.query(
            "job_log",
            &[
                Arg::Value(Uint(revision)),
                Arg::Value(Bytes(key)),
                Arg::Value(Uint(after)),
            ],
            |row| {
                let attempt = number(&row, 0)?;
                if attempt > last {
                    return Ok(());
                }
                if !shown {
                    page.text(r#"<h2 id="jobs">Scheduled checks</h2>"#)?;
                    shown = true;
                }
                let job = Id::Sha256(bytes(&row, 1)?);
                let original = Id::Sha256(bytes(&row, 2)?);
                let (stage, _, state) = capacity::labels(text(&row, 3)?, text(&row, 4)?)?;
                // Attempts list in order; a finished one says when.
                page.markup(format_args!(
                    r#"<div class="tools"><span>{stage} · {state}"#
                ))?;
                match number(&row, 6)? {
                    0 => {}
                    ms => page.markup(format_args!(" · {}", overrides::Utc(ms)))?,
                }
                page.text("</span>")?;
                log::link(page, job)?;
                if original != ticket {
                    page.markup(format_args!(
                        r#"<a href="?history={original}">Original PR</a>"#
                    ))?;
                }
                page.text("</div>")?;
                Ok(())
            },
        )?;
    }
    if !shown && latest > 1 {
        page.text(r#"<p id="jobs">No scheduled checks in this range.</p>"#)?;
    }
    if after > 0 {
        page.markup(format_args!(
            r#"<a href="?history={ticket}&amp;through={after}#jobs">Earlier attempts</a> "#
        ))?;
    }
    if last < latest {
        page.markup(format_args!(
            r#"<a href="?history={ticket}#jobs">Latest attempts</a>"#
        ))?;
    }
    Ok(())
}

/// A commit ID's first 12 hexadecimal digits, from its stored text.
pub(super) fn short_hex(page: &mut Page<'_, impl Reservations>, id: &str) -> Render {
    page.text("<code>")?;
    page.escape(id.get(..12).unwrap_or(id).as_bytes(), false)?;
    page.text("</code>")
}

/// An English ordinal: 1st, 2nd, 3rd, 4th, 11th.
pub(super) struct Nth(pub(super) u64);

impl std::fmt::Display for Nth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.0;
        let suffix = match (n % 100, n % 10) {
            (11..=13, _) => "th",
            (_, 1) => "st",
            (_, 2) => "nd",
            (_, 3) => "rd",
            _ => "th",
        };
        write!(f, "{n}{suffix}")
    }
}

// Pages of 64 pushes scanned: past 1,024, a PR shows no ordinal.
const PUSHES: usize = 16;

/// Which submitted push of its branch a PR's revision was.
pub(super) fn push_number(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    token: &[u8; 32],
) -> Result<Option<u64>, Failure> {
    let mut position = None;
    db.query("ticket_position", &[Arg::Value(Bytes(token))], |row| {
        let topic =
            td_alloc::string_in(admission, text(&row, 0)?).map_err(|_| refs::Error::Allocation)?;
        position = Some((topic, number(&row, 1)?));
        Ok(())
    })?;
    match position {
        Some((topic, revision)) => nth_push(db, &topic, revision),
        None => Ok(None),
    }
}

/// Which submitted push of its branch this one was.
pub(super) fn nth_push(
    db: &mut Db<'_>,
    topic: &str,
    revision: u64,
) -> Result<Option<u64>, Failure> {
    // `submissions` pages 64 pushes at a time in generation order.
    let (mut after, mut count) = (0, 0u64);
    for _ in 0..PUSHES {
        let (mut rows, mut found, mut last) = (0usize, false, after);
        db.query(
            "submissions",
            &[Arg::Value(Text(topic)), Arg::Value(Uint(after))],
            |row| {
                rows += 1;
                last = number(&row, 0)?;
                if last <= revision {
                    count += 1;
                    found |= last == revision;
                }
                Ok(())
            },
        )?;
        if found {
            return Ok(Some(count));
        }
        if rows < 64 || last > revision {
            return Ok(None);
        }
        after = last;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::Nth;

    #[test]
    fn ordinals() {
        for (n, text) in [
            (1, "1st"),
            (2, "2nd"),
            (3, "3rd"),
            (4, "4th"),
            (11, "11th"),
            (12, "12th"),
            (13, "13th"),
            (21, "21st"),
            (102, "102nd"),
            (111, "111th"),
        ] {
            assert_eq!(Nth(n).to_string(), text);
        }
    }
}
