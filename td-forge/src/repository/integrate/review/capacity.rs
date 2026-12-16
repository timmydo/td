//! The private integrator can adjust enrolled builders, never enroll a peer.
use super::*;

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
    builders::locked(path, |db, root| {
        db.snapshot(|db| {
            if !protected(db)? {
                return Err(invalid().into());
            }
            let ready = db.ready;
            pool::visit(db, root, |row, activity| {
                any = true;
                machine(page, (!paired).then_some(&ready), row, activity)
            })
        })
    })?;
    if !any {
        page.text("<p>No builders enrolled. Use <code>set-builder</code> on the forge.</p>")?;
    }
    Ok(())
}

fn machine(
    page: &mut Page<'_, impl Reservations>,
    ready: Option<&td_db_client::wire::Ready>,
    row: Row<'_>,
    activity: pool::Activity,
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
    page.markup(format_args!(
        r#"<small>Version {version} &middot; Last edited by "#
    ))?;
    page.escape(actor.as_bytes(), false)?;
    page.text("</small></section>")?;

    Ok(())
}

pub(super) fn edit(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    actor: &str,
    body: &str,
) -> Result<(), Failure> {
    let (key, rest) = body.split_once("&priority=").ok_or(Failure::Usage)?;
    let (priority, capacity) = rest.split_once("&capacity=").ok_or(Failure::Usage)?;
    let (key, digest) = key.rsplit_once('.').ok_or(Failure::Usage)?;
    let (name, version) = key.rsplit_once('.').ok_or(Failure::Usage)?;
    let token = checks::digest(digest)?;
    let edit = builders::Settings::parse(name, version, priority, capacity)?;
    if edit.previous == 0 {
        return Err(Failure::Usage);
    }
    page.markup(format_args!(
        r#"<h1>Saved {name}</h1><p>Priority {priority} &middot; Slot limit {capacity}</p>
        <a href="?builders">Return to builders</a>"#
    ))?;
    edit.configure(path, actor, |db| {
        if binding(&db.ready, name, edit.previous) != token {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}
