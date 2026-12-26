//! The private integrator can adjust enrolled builders, never enroll a peer.
use super::*;
mod performance;

fn binding(ready: &td_db_client::wire::Ready, name: &str, version: u64) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"td-forge builder edit v1\0");
    digest.update(&ready.store_id);
    digest.update(&ready.store_epoch);
    digest.update(&version.to_be_bytes());
    digest.update(name.as_bytes());
    digest.finalize()
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    paired: bool,
) -> Result<(), Failure> {
    page.text(
        "<div class=\"row\"><h1>Builders</h1><a href=\"?builders\">Refresh</a></div>
        <p>Higher priority takes the next job. Equal priorities rotate.
        Running checks finish normally when a machine drains.</p>",
    )?;
    let mut any = false;
    pool::short_of_room(path, |name, free, needed| full(page, name, free, needed))?;
    pool::cleaned(path, |name, found| clean(page, name, found))?;
    builders::locked(path, |db, root| {
        db.snapshot(|db| {
            if !protected(db)? {
                return Err(invalid().into());
            }
            let ready = db.ready;
            let mut history = [performance::Machine::default(); 64];
            performance::read(db, &mut history)?;
            pool::visit(db, root, |row, activity| {
                any = true;
                let stats = history.get(performance::index(number(&row, 1)?)?).ok_or_else(invalid)?;
                machine(page, (!paired).then_some(&ready), row, activity, stats)
            })?;
            if any {
                page.text("<p>Performance covers the latest 256 pool assignments across all builders and versions.
                    Daily completions count verdicts in the past 24 hours within this sample.
                    Queue time starts when the stage becomes eligible. Run time includes transfer and reporting.
                    A failed check can reflect the submission itself.</p>")?;
            }
            recent(page, db)
        })
    })?;
    if !any {
        page.text("<p>No builders enrolled. Use <code>set-builder</code> on the forge.</p>")?;
    }
    Ok(())
}

/// Why a builder without room on its disk is idle.
pub(super) fn full(
    page: &mut Page<'_, impl Reservations>,
    name: &str,
    free: u16,
    needed: u16,
) -> Result<(), Failure> {
    page.markup(format_args!(
        "<p>{name} takes no checks: {free} GB free, {needed} needed.</p>"
    ))?;
    Ok(())
}

/// What a builder's last clean check of main found, or why its other checks
/// wait for one.
pub(super) fn clean(
    page: &mut Page<'_, impl Reservations>,
    name: &str,
    found: ready::Finding<'_>,
) -> Result<(), Failure> {
    if found.verdict == ready::Verdict::Run {
        page.markup(format_args!(
            "<p>{name} runs every check on main from an empty disk, since none has \
             passed there for 14 days. Until it ends, full checks wait or go to \
             another builder. Result checks, documents-only checks and retries \
             go on where a slot is free for them.</p>"
        ))?;
        return off(page, name, found.off);
    }
    let (did, end) = match found.verdict {
        ready::Verdict::Pass => ("ran", "All passed."),
        ready::Verdict::Fail => ("ran", "<span class=\"badge del\">Failed</span>"),
        _ => (
            "could not finish",
            "<span class=\"badge del\">No result</span>",
        ),
    };
    page.markup(format_args!("<p>{name} {did} every check on main at "))?;
    history::short_hex(page, found.commit)?;
    page.markup(format_args!(" from an empty disk. {end}</p>"))?;
    off(page, name, found.off)?;
    if !found.names.is_empty() {
        page.text("<ul>")?;
        for step in found.names.lines() {
            page.text("<li><code>")?;
            page.escape(step.as_bytes(), false)?;
            page.text("</code></li>")?;
        }
        page.text("</ul>")?;
    }
    match found.contradicted {
        0 => {}
        1 => page.text("<p>1 step had passed before on the same content. That pass is no longer used.</p>")?,
        n => page.markup(format_args!(
            "<p>{n} steps had passed before on the same content. Those passes are no longer used.</p>"
        ))?,
    }
    Ok(())
}

/// Says that a builder's passes are not reused.
fn off(page: &mut Page<'_, impl Reservations>, name: &str, off: bool) -> Result<(), Failure> {
    if off {
        page.markup(format_args!(
            "<p>{name} reuses no earlier result until such a check passes: \
             every check runs all its steps.</p>"
        ))?;
    }
    Ok(())
}

fn recent(page: &mut Page<'_, impl Reservations>, db: &mut Db<'_>) -> Result<(), Failure> {
    let mut shown = false;
    db.query("recent_assignments", &[], |r| {
        if !shown {
            page.text(
                "<h2>Recent assignments</h2>
            <p>The latest 32 assignments appear newest first.
            An open attempt can outlive a connection.
            Check live slots above before retrying.</p>",
            )?;
            shown = true;
        }
        assignment(page, r)
    })
}

pub(super) fn labels(
    stage: &str,
    state: &str,
) -> Result<(&'static str, &'static str, &'static str), Failure> {
    let stage = match stage {
        "full" => "Full check",
        "record" => "Result check",
        _ => return Err(invalid().into()),
    };
    let (style, state) = match state {
        "pass" => ("badge good", "Passed"),
        "fail" => ("badge del", "Failed"),
        "running" => ("badge", "Running"),
        "superseded" => ("badge", "Superseded"),
        "canceled" => ("badge", "Canceled"),
        _ => return Err(invalid().into()),
    };
    Ok((stage, style, state))
}

/// How long a claimed attempt ran, or has run so far.
pub(super) fn ran(
    page: &mut Page<'_, impl Reservations>,
    claimed: u64,
    finished: u64,
    running: bool,
) -> Render {
    if running {
        performance::running(page, claimed)
    } else {
        performance::times(page, 0, claimed, finished)
    }
}

/// One assignment as a person reads it: which check of which push,
/// on which builder, and how long it waited and ran.
fn assignment(page: &mut Page<'_, impl Reservations>, r: Row<'_>) -> Result<(), Failure> {
    let name = text(&r, 1)?;
    mirror::check_name(name).map_err(|_| invalid())?;
    let job = Id::Sha256(bytes(&r, 3)?);
    let ticket = Id::Sha256(bytes(&r, 4)?);
    let state = text(&r, 8)?;
    let (stage, style, words) = labels(text(&r, 5)?, state)?;
    let attempt = number(&r, 7)?;
    let Some(Value::Bool(report)) = r.get(10) else {
        return Err(invalid().into());
    };
    page.markup(format_args!(
        r#"<article><div><strong>{stage}</strong> of <a href="?history={ticket}">"#
    ))?;
    branch(page, text(&r, 9)?)?;
    page.text("</a> @ ")?;
    history::short_hex(page, text(&r, 14)?)?;
    page.text(" on <strong>")?;
    page.escape(name.as_bytes(), false)?;
    page.text("</strong>")?;
    if attempt > 1 {
        page.markup(format_args!(", attempt {attempt}"))?;
    }
    let claimed = number(&r, 12)?;
    performance::times(page, number(&r, 11)?, claimed, number(&r, 13)?)?;
    if state == "running" {
        performance::running(page, claimed)?;
    }
    page.text(r#"<div class="tools">"#)?;
    log::link(page, job)?;
    if report {
        page.markup(format_args!(r#"<a href="?report={job}">Ready report</a>"#))?;
    }
    page.markup(format_args!(
        r#"</div></div><a class="{style}" href="?log={job}">{words}</a></article>"#
    ))?;
    Ok(())
}

fn machine(
    page: &mut Page<'_, impl Reservations>,
    ready: Option<&td_db_client::wire::Ready>,
    row: Row<'_>,
    activity: pool::Activity,
    stats: &performance::Machine,
) -> Result<(), Failure> {
    let name = text(&row, 0)?;
    mirror::check_name(name).map_err(|_| invalid())?;
    let version = number(&row, 2)?;
    let priority = number(&row, 3)?;
    let capacity = number(&row, 4)?;
    let actor = text(&row, 6)?;
    let idle = activity.idle;
    let busy = activity.busy;
    let free = idle.min(capacity.saturating_sub(busy));
    let state = match (capacity, busy, idle, free) {
        (0, 0, _, _) => "Drained",
        (0, _, _, _) => "Draining",
        (_, 0, 0, _) => "Offline",
        (_, _, _, 0) => "Busy",
        _ => "Available",
    };
    let style = if free > 0 { "badge good" } else { "badge" };
    page.markup(format_args!(
        r#"<section class="builder"><div class="row"><h2>{name}</h2>
<span class="{style}">{state}</span></div>
<p>{free} available &middot; {busy} busy &middot; {idle} idle</p>"#
    ))?;
    if capacity > 0 && idle == 0 && busy == 0 {
        page.text(
            "<p>No live slots. Check that the worker is enabled and can reach the forge.</p>",
        )?;
    } else if idle > free && capacity > 0 {
        page.text("<p>The slot limit keeps some idle slots from taking work.</p>")?;
    }
    stats.show(page)?;
    if let Some(ready) = ready {
        let token = Id::Sha256(binding(ready, name, version));
        page.markup(format_args!(r#"<form method="post" action="?">
<input type="hidden" name="builder" value="{name}.{version}.{token}">
<label>Priority <input type="number" name="priority" min="0" max="65535" required value="{priority}"></label>
<label>Slot limit <input type="number" name="capacity" min="0" max="16" required value="{capacity}"></label>
<button>Save</button></form>"#))?;
    } else {
        page.markup(format_args!(
            "<p>Priority {priority} &middot; Slot limit {capacity}</p>"
        ))?;
    }
    page.text("<small>Last edited by ")?;
    page.escape(actor.as_bytes(), false)?;
    page.text("</small></section>")?;

    Ok(())
}

/// Save one machine's settings; Builders then shows them and the editor.
pub(super) fn edit(path: &Path, actor: &str, body: &str) -> Result<(), Failure> {
    let (key, rest) = body.split_once("&priority=").ok_or(Failure::Usage)?;
    let (priority, capacity) = rest.split_once("&capacity=").ok_or(Failure::Usage)?;
    let (key, digest) = key.rsplit_once('.').ok_or(Failure::Usage)?;
    let (name, version) = key.rsplit_once('.').ok_or(Failure::Usage)?;
    let token = checks::digest(digest)?;
    let edit = builders::Settings::parse(name, version, priority, capacity)?;
    if edit.previous == 0 {
        return Err(Failure::Usage);
    }
    edit.configure(path, actor, |db| {
        if binding(&db.ready, name, edit.previous) != token {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}
