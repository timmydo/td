//! Read a ticket after it has left the actionable queue.
use super::*;

pub(super) fn link(page: &mut Page<'_, impl Reservations>, key: Id) -> Render {
    page.markup(format_args!(
        "<p><a href=\"?history={key}\">Decision history</a></p>"
    ))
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
        "<p>{name} &middot; Attempt {}<br><code>{}</code></p>",
        pass.attempt,
        Id::Sha256(pass.evidence)
    ))
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    token: &[u8; 32],
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| render(db, page, token))
    })
}

fn render(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
) -> Result<(), Failure> {
    let (revision, context, current, split) = eligibility(db, token)?;
    let args = [Arg::Value(Bytes(token))];
    page.text("<h1>Decision history</h1>")?;
    db.query("ticket", &args, |row| {
        page.text("<h2>")?;
        page.review_text(text(&row, 0)?.as_bytes(), false)?;
        page.markup(format_args!("</h2><p>Revision {revision}</p><dl>"))?;
        for (n, name) in [
            (1, "Submitted tip"),
            (2, "Through"),
            (3, "Previous main"),
            (4, "Proposed result"),
        ] {
            page.markup(format_args!("<dt>{name}</dt><dd><code>"))?;
            page.escape(text(&row, n)?.as_bytes(), false)?;
            page.text("</code></dd>")?;
        }
        page.markup(format_args!(
            "<dt>Ticket</dt><dd><code>{}</code></dd></dl>",
            Id::Sha256(*token)
        ))?;
        Ok(())
    })?;
    task(db, page, revision)?;
    feedback::list(db, page, token, false)?;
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
    page.text("<h2>Approval record</h2>")?;
    if let Some(a) = checks.approval {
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
