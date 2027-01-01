//! The devboxes page: the machines as they report themselves, each with a
//! link and a command to its sessions, and the way to the browser console.
use super::*;
use own::machines::{Key, Kind};

pub(super) fn page(
    out: impl Write,
    path: &Path,
    actor: &str,
    consoles: &console::Hub,
    site: &str,
) -> Result<(), Failure> {
    let started = Instant::now();
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut page = Page {
        admission: &admission,
        body: Vec::new(),
    };
    page.text(include_str!("../../review.html"))?;
    greet(&mut page, actor, true)?;
    let shown = show(&mut page, path, consoles, site);
    if let Err(failure) = &shown {
        log(Some("devboxes"), started, failure);
        return failed(out, failure, false, "The machines cannot be read.");
    }
    page.text("</main></body></html>")?;
    respond(out, "200 OK", &page.body)
}

fn role(kind: Kind) -> &'static str {
    match kind {
        Kind::Builder => "Builder",
        Kind::Reviewer => "Reviewer",
        Kind::Agent => "Agent",
    }
}

fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    consoles: &console::Hub,
    site: &str,
) -> Result<(), Failure> {
    let all = own::machines::load(page.admission, path)?;
    let now = checks::timestamp_ms();
    page.text(
        r#"<div class="row"><h1>Devboxes</h1><nav class="tools"><a href="?builders">Builders</a><a href="?devboxes">Refresh</a></nav></div>"#,
    )?;
    if all.is_empty() {
        page.text(
            "<p>No check worker or reviewer is enrolled, and no agent reports a machine.</p>",
        )?;
    } else {
        page.text("<p>Each machine reports itself once a minute. To open a session, copy its command into a terminal: one click selects all of it. It needs the machine's name in your <code>~/.ssh/config</code>.</p>")?;
    }
    for (first, keys) in own::machines::rows(&all) {
        // `--machine` and the owner's label can give two machines one name.
        let twin = all.iter().any(|key| key.only_named_as(first));
        row(page, first, keys, twin, now)?;
    }
    let mut buf = [0; 8193];
    let listed = console::listed(consoles, site, &mut buf);
    let broken = listed.is_err();
    let mut any = false;
    for name in listed.iter().flatten().flatten().map(|guest| guest.name) {
        any = true;
        if !all.iter().any(|key| key.machine() == Some(name)) {
            page.markup(format_args!(
                "<h2><bdi>{name}</bdi></h2><p>Nothing there reports to the forge. You listed it for the browser console.</p>"
            ))?;
        }
    }
    page.text("<h2>Browser console</h2>")?;
    Ok(page.text(match (any, broken) {
        (_, true) => "<p>Cannot read its list of machines for this address. Check the handler's configuration.</p>",
        (true, _) => r#"<p><a href="?console">Open a session in this browser</a></p>"#,
        _ => "<p>It is not set up. td-forge/DEVBOXES.md says how.</p>",
    })?)
}

fn row<'a>(
    page: &mut Page<'_, impl Reservations>,
    first: &Key,
    keys: impl Iterator<Item = &'a Key>,
    twin: bool,
    now: u64,
) -> Render {
    let machine = first.machine();
    match machine {
        Some(name) => {
            page.markup(format_args!("<h2><bdi>{name}</bdi></h2>"))?;
            if twin {
                page.text(match first.is_started() {
                    true => "<p>Another row has this name too. Here a program gave it with <code>--machine</code>.</p>",
                    false => "<p>Another row has this name too. Here it is the label that you gave the key.</p>",
                })?;
            }
        }
        None => page.markup(format_args!(
            "<h2>Machine of {} <bdi>{}</bdi></h2><p>It has no name to connect by. Start its program with <code>--machine NAME</code>, or give its key a label when you add it.</p>",
            first.kind.word(),
            first.name.as_str()
        ))?,
    }
    // The last one whose sessions are listed.
    let mut before: Option<&Key> = None;
    for key in keys {
        let report = key.report();
        let same = |other: &Key| Some(other.report()?.repeats(report.as_ref()?));
        let again = before.and_then(same) == Some(true);
        reporter(page, key, machine, again, now)?;
        if !again && report.is_some_and(|r| r.lists()) {
            before = Some(key);
        }
    }
    Ok(())
}

/// What one key says of the machine, under its own name: another key that
/// gives the same name for its machine changes nothing here.
fn reporter(
    page: &mut Page<'_, impl Reservations>,
    key: &Key,
    machine: Option<&str>,
    again: bool,
    now: u64,
) -> Render {
    page.markup(format_args!(
        "<article><div><strong>{} <bdi>{}</bdi></strong></div>",
        role(key.kind),
        key.name.as_str()
    ))?;
    let needs_you = key.needs_you(now);
    match (key.online(now), key.last_ms()) {
        _ if needs_you => page.text(r#"<span class="badge needs">Needs you</span></article>"#)?,
        (true, _) => page.text(r#"<span class="badge good">Online</span></article>"#)?,
        (_, 0) => page.text(r#"<span class="badge">Never seen</span></article>"#)?,
        (_, last) => page.markup(format_args!(
            r#"<span class="badge">Last seen {}</span></article>"#,
            overrides::Utc(last)
        ))?,
    }
    if needs_you {
        page.text("<p>It takes no reviews: its agent's program failed on two different pushes, one after the other. Most often it has to sign in again. <code>td-forge reviewer status</code> on that machine shows each reviewer there and what its program said last. Once that is mended, <code>td-forge reviewer enable</code>, followed by its name there if it has one, lets it go on. No review was posted for them; one that shows as failed has to be asked for again.</p>")?;
    }
    page.text("<p>")?;
    let s = if key.running == 1 { "" } else { "s" };
    match key.kind {
        Kind::Builder => page.markup(format_args!("{} check{s} running. ", key.running))?,
        Kind::Reviewer => page.markup(format_args!("{} review{s} running. ", key.running))?,
        Kind::Agent => page.text("An agent's key reports this machine. ")?,
    }
    if let Some(short) = &key.short {
        page.markup(format_args!(
            "It takes no checks: {} GB free, {} needed. ",
            short.free, short.needed
        ))?;
    }
    let Some(report) = key.report() else {
        return page.text("It does not report its machine.</p>");
    };
    if !key.fresh(now) {
        page.text("What follows is from its last report. ")?;
    }
    if let Some((load, cores)) = report.load {
        page.markup(format_args!("Load {load} on {cores} cores. "))?;
    }
    if let Some((free, all)) = report.memory {
        page.markup(format_args!(
            "{} of {} GB memory free. ",
            free >> 10,
            all >> 10
        ))?;
    }
    if let Some((free, all)) = report.disk {
        page.markup(format_args!("{free} of {all} GB disk free. "))?;
    }
    match report.system {
        None => page.text("It does not run td.")?,
        Some(id) => {
            let mut hex = [0; 64];
            page.text("td ")?;
            let hex = format_into(&mut hex, format_args!("{id}")).map_err(|_| Error::Limit)?;
            history::short_hex(page, hex)?;
            page.text(".")?;
        }
    }
    if let Some(host) = report.host {
        page.markup(format_args!(" It calls itself <bdi>{host}</bdi>."))?;
    }
    page.text("</p>")?;
    folders(page, &report)?;
    let of = report.account.unwrap_or("its account");
    let Some(mut sessions) = report.sessions() else {
        return page.markup(format_args!(
            "<p>The td-mux sessions of <bdi>{of}</bdi> are not known.</p>"
        ));
    };
    if again {
        return page.markup(format_args!(
            "<p>The same td-mux sessions of <bdi>{of}</bdi> as above.</p>"
        ));
    }
    let Some(one) = sessions.next() else {
        return page.markup(format_args!(
            "<p><bdi>{of}</bdi> has no td-mux session.</p>"
        ));
    };
    page.markup(format_args!("<p>td-mux sessions of <bdi>{of}</bdi>."))?;
    page.text(match machine {
        Some(_) => " In td's browser a link opens its session, once you allow it. Elsewhere use the command.</p>",
        None => "</p>",
    })?;
    for (name, state) in std::iter::once(one).chain(sessions) {
        page.text(r#"<article class="key">"#)?;
        match machine {
            // td-mux says that no such session answers.
            Some(host) if state != "unavailable" => page.markup(format_args!(
                r#"<div><a href="td-mux://{host}/{name}"><bdi>{name}</bdi></a> <small>{state}</small></div><code>ssh -t {host} td-mux attach {name}</code>"#
            ))?,
            _ => page.markup(format_args!(
                "<div><bdi>{name}</bdi> <small>{state}</small></div>"
            ))?,
        }
        page.text("</article>")?;
    }
    Ok(())
}

/// Whose build folders take the most, in the clones that the worker clears.
fn folders(page: &mut Page<'_, impl Reservations>, report: &machine::Report<'_>) -> Render {
    let mut open = false;
    for (mib, name) in report.folders() {
        page.text(if open {
            ", "
        } else {
            "<p>Largest build folders: "
        })?;
        open = true;
        branch(page, name)?;
        match mib >> 10 {
            0 => page.markup(format_args!(" {mib} MB"))?,
            gib => page.markup(format_args!(" {gib} GB"))?,
        }
    }
    page.text(if open { ".</p>" } else { "" })
}
