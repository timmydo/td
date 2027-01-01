//! Agents' reviews on the PR and its history, and what the PR waits for
//! (DESIGN.md, "Agents' reviews").
use super::*;
use opinion::wanted::{self, Progress};
use opinion::{Gate, Holder, Review, Verdict};
use td_git::pack::Error;

/// What the texts of a page's reviews may take of it, escaped. The rest,
/// a PR's changes and decisions included, stays whatever a reviewer wrote.
pub(super) const PR_ROOM: usize = 256 << 10;
const HISTORY_ROOM: usize = 1 << 20;

/// What the review that leads the page says for the owner, ahead of the
/// changes. Without such a part it stands whole among the others.
pub(super) fn about(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    leads: Option<&Review>,
) -> Render {
    let Some(review) = leads else {
        return Ok(());
    };
    // Its entry below says that a text cannot be read.
    let Ok(text) = review.load(page.admission, objects) else {
        return Ok(());
    };
    let Some((part, _)) = std::str::from_utf8(&text).ok().and_then(opinion::parts) else {
        return Ok(());
    };
    page.text(r#"<section class="overview" id="about"><strong>What this changes</strong>"#)?;
    paragraphs(page, part)?;
    page.text("<small>Written by the reviewing agent ")?;
    page.escape(review.reviewer.as_bytes(), false)?;
    page.markup(format_args!(
        ". Verdict: {}. <a href=\"#reviews\">Its findings</a></small></section>",
        says(review.verdict)
    ))
}

/// Text whose paragraphs are parted by blank lines.
fn paragraphs(page: &mut Page<'_, impl Reservations>, text: &str) -> Render {
    let mut open = false;
    // The last one ends below.
    for line in text.lines().chain([""]) {
        if !line.trim().is_empty() {
            page.text(if open { "\n" } else { "<p>" })?;
            page.review_text(line.as_bytes(), true)?;
            open = true;
        } else if open {
            page.text("</p>")?;
            open = false;
        }
    }
    Ok(())
}

/// What the review of a landed PR says: its part for the owner, and its
/// findings folded. `room` is what the parts and the findings of the page may
/// still take.
pub(super) fn told(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    review: &Review,
    room: &mut (usize, usize),
) -> Render {
    let text = match review.load(page.admission, objects) {
        Ok(text) => text,
        Err(_) => return page.text("<p>The text of its review cannot be read.</p>"),
    };
    let split = std::str::from_utf8(&text).ok().and_then(opinion::parts);
    let (part, notes) = match split {
        Some((part, findings)) => (Some(part), findings.as_bytes()),
        None => (None, text.as_slice()),
    };
    if let Some(part) = part {
        fitting(page, &mut room.0, |page| paragraphs(page, part))?;
    }
    if notes.trim_ascii().is_empty() {
        return Ok(());
    }
    page.markup(format_args!(
        "<details><summary>{}: {}</summary>",
        if part.is_some() {
            "Findings"
        } else {
            "The review"
        },
        says(review.verdict)
    ))?;
    words(page, notes, &mut room.1)?;
    page.text("</details>")
}

fn says(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Approve => "Approved",
        Verdict::Comment => "Approved with comments",
        Verdict::Wait => "Asks for a fix",
    }
}

/// The line that names a review, up to where more can be said of it.
pub(super) fn brief(page: &mut Page<'_, impl Reservations>, review: &Review) -> Render {
    let verdict = says(review.verdict);
    page.markup(format_args!("<article><strong>{verdict}</strong><span>"))?;
    page.escape(review.reviewer.as_bytes(), false)?;
    page.text(" &middot; ")?;
    page.escape(review.model.as_bytes(), false)?;
    page.text(", ")?;
    page.escape(review.effort.as_bytes(), false)?;
    page.markup(format_args!(" &middot; {}", overrides::Utc(review.at_ms)))
}

/// One review. If it `leads` the page, only its findings follow here.
pub(super) fn entry(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    review: &Review,
    leads: bool,
    room: &mut usize,
) -> Render {
    brief(page, review)?;
    page.text("</span></article>")?;
    let Ok(text) = review.load(page.admission, objects) else {
        return page.text("<p>Its text cannot be read.</p>");
    };
    let mut said = text.as_slice();
    let whole = std::str::from_utf8(said).ok().filter(|_| leads);
    if let Some((_, findings)) = whole.and_then(opinion::parts) {
        page.text(r##"<p>What it says of the change stands <a href="#about">above</a>.</p>"##)?;
        said = findings.as_bytes();
    }
    words(page, said, room)
}

/// What a review or a comment says, if it fits `room`, the rest of which stays.
pub(super) fn words(
    page: &mut Page<'_, impl Reservations>,
    said: &[u8],
    room: &mut usize,
) -> Render {
    if said.is_empty() {
        return Ok(());
    }
    fitting(page, room, |page| {
        page.text("<pre class=\"commit\"><span>")?;
        page.review_text(said, true)?;
        page.text("</span></pre>")
    })
}

/// Draw a text if it fits `room`, or say that it does not.
fn fitting<A: Reservations>(
    page: &mut Page<'_, A>,
    room: &mut usize,
    draw: impl FnOnce(&mut Page<'_, A>) -> Render,
) -> Render {
    let mark = page.body.len();
    let shown = draw(page);
    let taken = page.body.len().saturating_sub(mark);
    match (shown, room.checked_sub(taken)) {
        (Ok(()), Some(rest)) => {
            *room = rest;
            Ok(())
        }
        (Ok(()) | Err(Error::Limit), _) => {
            page.body.truncate(mark);
            page.text("<p>Its text is too long to show here.</p>")
        }
        (Err(e), _) => Err(e),
    }
}

/// How the review asked for stands, in a few words.
pub(super) fn stands(progress: Progress, gate: Gate) -> Option<&'static str> {
    match progress {
        Progress::None => None,
        Progress::Wanted => Some("Review wanted"),
        Progress::Offline if gate.lacks().is_some() => {
            Some("Review wanted: no reviewer for it online")
        }
        Progress::Offline => Some("Review wanted: no reviewer online"),
        Progress::Reviewing => Some("Reviewing"),
        Progress::Failed => Some("Review failed"),
    }
}

/// The same in full, with the button that asks for one.
fn asked(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    (progress, gate): (Progress, Gate),
    reviewed: bool,
) -> Render {
    let says = match progress {
        Progress::None if reviewed => "",
        Progress::None => "No agent has reviewed this push yet.",
        Progress::Wanted => "Review wanted. A reviewer takes it when it is free.",
        Progress::Offline if gate.lacks().is_some() => "Review wanted, but no reviewer for it is online: none that it needs has asked for work in the last minute.",
        Progress::Offline => "Review wanted, but no reviewer online: none has asked for work in the last minute.",
        Progress::Reviewing => "Reviewing: an agent reads this push now.",
        Progress::Failed => "The review failed twice: its command ended without a verdict, or not in time. The log on the reviewer's machine says why.",
    };
    if !says.is_empty() {
        page.markup(format_args!("<p id=\"asked\">{says}</p>"))?;
    }
    if matches!(
        progress,
        Progress::Wanted | Progress::Offline | Progress::Reviewing
    ) {
        return Ok(());
    }
    let another = if reviewed { "another" } else { "a" };
    page.markup(format_args!(
        r#"<form method="post" action="?"><button name="ask" value="{}">Ask for {another} review</button></form>"#,
        Id::Sha256(*token)
    ))
}

/// Ask for a review of the push whose page was shown, on whatever main it
/// was prepared since.
pub(super) fn submit(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    requested: &mut Target,
    value: &str,
) -> Result<After, Failure> {
    let token = checks::digest(value)?;
    let key = Id::Sha256(token);
    *requested = Target::Ticket(key);
    let mut push = None;
    connect(|db| {
        db.query("ticket_position", &[Arg::Value(Bytes(&token))], |r| {
            let topic = td_alloc::string_in(admission, text(&r, 0)?)
                .map_err(|_| refs::Error::Allocation)?;
            push = Some((topic, number(&r, 1)?));
            Ok(())
        })
    })?;
    let (topic, revision) = push.ok_or(Failure::MissingCandidate)?;
    wanted::ask(
        admission,
        path,
        wanted::By::Owner(actor),
        &topic,
        Some(revision),
    )?;
    // Main may have moved since that page: show the PR as it is now. It was
    // asked for, so if that cannot be read the page that was shown has to do.
    let now = connect(|db| opinion::prepared(db, &topic)).unwrap_or(Some(token));
    Ok(now.map_or(After::Queue, |ticket| After::Pr(Id::Sha256(ticket))))
}

/// What was said of the PR: each reviewer's latest review of this push whole,
/// how the one asked for stands, unless what is shown takes none, and the
/// comments and other reviews of its pushes. The review that `leads` the page
/// has its first part above.
#[allow(clippy::too_many_arguments)]
pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    token: &[u8; 32],
    (list, leads): (&[Review], Option<&Review>),
    gate: Gate,
    progress: Option<Progress>,
    talk: &talk::Talk,
    paired: bool,
) -> Render {
    page.text("<h2 id=\"reviews\">Reviews and comments</h2>")?;
    match progress {
        Some(progress) => asked(page, token, (progress, gate), !list.is_empty())?,
        None => page.text("<p>Agents review whole branches, not a part of one.</p>")?,
    }
    let latest = || list.iter().filter(|r| r.latest);
    if let Some(lacks) = gate.lacks() {
        page.markup(format_args!(
            "<p id=\"family\">Not reviewed enough{lacks}.</p>"
        ))?;
    }
    if !gate.covered && latest().any(|r| r.verdict != Verdict::Wait) {
        page.text("<p>An approval below was for other commits of this push. It does not count for this result, which needs a review of its own.</p>")?;
    }
    // Not for a part of a push: a review is of a whole one.
    let accept = progress.map(|_| (token, gate));
    talk::show(page, objects, talk, (list, leads), accept, paired)
}

/// History's record: every review of the push, by reviewer.
pub(super) fn history(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    list: &[Review],
) -> Render {
    if list.is_empty() {
        return Ok(());
    }
    page.text("<h2>Agents' reviews of this push</h2>")?;
    let mut room = HISTORY_ROOM;
    for review in list {
        if !review.latest {
            page.text("<p>Replaced by the reviewer's next one:</p>")?;
        }
        entry(page, objects, review, false, &mut room)?;
    }
    Ok(())
}

/// What the reviews make a candidate wait for, in a few words.
pub(super) fn wants(gate: Gate) -> Option<&'static str> {
    if gate.held == Some(Holder::Owner) {
        Some("Waiting for a fix: you asked for one")
    } else if gate.held.is_some() {
        Some("Waiting for a fix: an agent holds it")
    } else if gate.wait {
        Some("Waiting for a fix: a review asks for one")
    } else if gate.missing() {
        Some("Waiting for an agent's review")
    } else {
        None
    }
}

/// What a PR without a standing approval still waits for.
pub(super) fn waits(page: &mut Page<'_, impl Reservations>, state: &str, gate: Gate) -> Render {
    let checks = match state {
        "unchecked" | "running" | "canceled" | "again" | "await-record" => Some("its checks"),
        "fail" => Some("checks that pass"),
        "stacked" => Some("the PR below"),
        _ => None,
    };
    let review = if gate.held == Some(Holder::Owner) {
        Some("a fix that you asked for")
    } else if gate.held.is_some() {
        Some("a fix that an agent holds it for")
    } else if gate.wait {
        Some("a fix that a review asks for")
    } else if gate.missing() {
        Some("an agent's review")
    } else {
        None
    };
    let owner = if state == "approved" {
        "you to land it"
    } else {
        "your approval"
    };
    page.text(r#"<p class="overview" id="waits"><strong>Waiting for "#)?;
    let parts = [checks, review, gate.awaits.part(), Some(owner)];
    let count = parts.iter().flatten().count();
    for (i, part) in parts.iter().flatten().enumerate() {
        page.text(match i {
            0 => "",
            _ if i + 1 == count => " and ",
            _ => ", ",
        })?;
        page.text(part)?;
    }
    page.text("</strong>.")?;
    page.text("</p>")
}

/// What landing by hand would go without.
pub(super) fn caution(page: &mut Page<'_, impl Reservations>, gate: Gate) -> Render {
    match gate.held {
        Some(Holder::Owner) => page.text(
            "<p>You asked for a fix first. Landing this now is recorded as against that.</p>",
        )?,
        Some(Holder::Agent) => page.text(
            "<p>An agent holds this for a fix. Landing this now is recorded as against that.</p>",
        )?,
        None => {}
    }
    if gate.awaits.holds() {
        page.text("<p>It was to land after an issue is closed. Landing this now does not wait for that.</p>")?;
    }
    if gate.wait {
        page.text(
            "<p>A review asks for a fix first. Landing this now is recorded as against it.</p>",
        )
    } else if gate.missing() && gate.covered {
        page.text("<p>No review of a model family that it needs allows this. Landing it now does not wait for one.</p>")
    } else if gate.missing() {
        page.text("<p>No agent's review covers this result. Landing it now is recorded as without one.</p>")
    } else {
        Ok(())
    }
}

/// How a landing stood to the reviews, for its history.
pub(super) fn landed(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    ticket: &[u8; 32],
) -> Result<(), Failure> {
    db.query("landed", &[Arg::Value(Bytes(ticket))], |r| {
        let held = matches!(r.get(2), Some(Value::Bool(true)));
        let (accepted, issue) = (text(&r, 3)?, number(&r, 4)?);
        page.text(match text(&r, 1)? {
            "none" => " No agent's review covered it.",
            // An agent may have asked for one as well.
            "wait" if held => " The owner had asked for a fix.",
            "wait" if accepted != "-" => {
                " The owner accepted it despite a review that asked for a fix."
            }
            "wait" => " An agent's review or hold had asked for a fix.",
            "passed" => " An agent's review allowed it.",
            _ => "",
        })?;
        match accepted {
            "open" => page.text(" An issue with the review's findings is filed shortly.")?,
            "filed" => page.markup(format_args!(
                r#" The review's findings are <a href="/?issue={issue}">issue #{issue}</a>."#
            ))?,
            "unfiled" => page
                .text(" The review's findings could not be filed as an issue; they stand below.")?,
            _ => {}
        }
        Ok(())
    })
}
