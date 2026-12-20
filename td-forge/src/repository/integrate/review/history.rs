//! Read a ticket after it has left the actionable queue.
use super::*;

pub(super) fn link(page: &mut Page<'_, impl Reservations>, key: Id) -> Render {
    page.markup(format_args!(
        "<p><a href=\"?history={key}\">Decision history</a></p>"
    ))
}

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
            "Previous revision",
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
        ("later_revision", "Next revision", branch.as_slice(), true),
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
            let revision = number(&row, 1)?;
            let sequence = number(&row, 2)?;
            page.markup(format_args!(
                r#"<a href="?history={key}">{label} <small>Rev {revision} · Plan {sequence}</small></a>"#
            ))?;
            Ok(())
        })?;
    }
    if any {
        page.text("</nav>")?;
    }
    Ok(())
}

pub(super) fn problem(
    out: impl Write,
    status: &str,
    message: &str,
    key: Target,
) -> Result<(), Failure> {
    let mut buf = [0; 512];
    let queue = "<a href=\"?\">Queue</a>";
    let body = match key {
        Target::Ticket(key) => format_into(
            &mut buf,
            format_args!(
                "{message} <a href=\"?history={key}\">Decision history</a> &middot; {queue}"
            ),
        ),
        Target::Queue | Target::Builders => {
            format_into(&mut buf, format_args!("Review unavailable. {queue}"))
        }
    }
    .map_err(|_| invalid())?;
    respond(out, status, body.as_bytes())
}

fn evidence(page: &mut Page<'_, impl Reservations>, name: &str, pass: Pass) -> Render {
    page.markup(format_args!(
        "<details><summary>{name} &middot; Attempt {}</summary><code>{}</code></details>",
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
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| render(db, page, &token, through))
    })
}

fn render(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    through: u64,
) -> Result<(), Failure> {
    let (revision, context, current, split) = eligibility(db, token)?;
    let args = [Arg::Value(Bytes(token))];
    page.text("<h1>Decision history</h1>")?;
    db.query("ticket", &args, |row| {
        page.text("<h2>")?;
        branch(page, text(&row, 0)?)?;
        page.markup(format_args!(
            "</h2><details><summary>Revision {revision} details</summary><dl>"
        ))?;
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
            "<dt>Ticket</dt><dd><code>{}</code></dd></dl></details>",
            Id::Sha256(*token)
        ))?;
        Ok(())
    })?;
    related(db, page, token, false)?;
    let (_, sent) = feedback::list(db, page, token, false)?;
    task(db, page, revision, token, sent)?;
    let checks = Checks::read(db, revision, &context, token, split)?;
    let state = classify(db, token, current, &checks)?;
    if state == "landed" {
        db.query("landed", &args, |row| {
            let g = number(&row, 0)?;
            page.markup(format_args!("<p>Landed at generation {g}</p>"))?;
            Ok(())
        })?;
    } else if state == "stale" {
        page.text("<p>No longer eligible. This ticket did not land.</p>")?;
    } else {
        page.markup(format_args!(
            "<p><a href=\"?ticket={}\">Current review</a></p>",
            Id::Sha256(*token)
        ))?;
        badge(page, state)?;
    }
    waiver(db, page, token)?;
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
        if let Some(r) = a.record {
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
    let mut any = false;
    db.query("web_history", &args, |row| {
        any = true;
        let decision = match text(&row, 1)? {
            "approve" => "Approved",
            "land" => "Landed on main",
            name @ ("deferred" | "changes" | "rejected") => label(name),
            _ => return Err(invalid().into()),
        };
        page.markup(format_args!("<article><strong>{decision}</strong><span>"))?;
        page.escape(text(&row, 2)?.as_bytes(), false)?;
        page.text("</span></article>")?;
        Ok(())
    })?;
    if !any {
        page.text("<p>No browser decisions.</p>")?;
    }
    page.text("<p>CLI actions have no browser identity.</p>")?;
    Ok(())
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
                page.markup(format_args!(
                    r#"<div class="tools"><span>{stage} · Attempt {attempt} · {state}</span>"#
                ))?;
                log::link(page, job)?;
                if original != ticket {
                    page.markup(format_args!(
                        r#"<a href="?history={original}">Original ticket</a>"#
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
