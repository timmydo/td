//! Agents' reviews on the PR and its history, and what the PR waits for
//! (DESIGN.md, "Agents' reviews").
use super::*;
use opinion::wanted::{self, Progress};
use opinion::{Gate, Review, Verdict};
use td_git::pack::Error;

/// What the texts of a page's reviews may take of it, escaped. The rest,
/// a PR's changes and decisions included, stays whatever a reviewer wrote.
const PR_ROOM: usize = 256 << 10;
const HISTORY_ROOM: usize = 1 << 20;

fn entry(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    review: &Review,
    room: &mut usize,
) -> Render {
    let verdict = match review.verdict {
        Verdict::Approve => "Approved",
        Verdict::Comment => "Approved with comments",
        Verdict::Wait => "Asks for a fix",
    };
    page.markup(format_args!("<article><strong>{verdict}</strong><span>"))?;
    page.escape(review.reviewer.as_bytes(), false)?;
    page.text(" &middot; ")?;
    page.escape(review.model.as_bytes(), false)?;
    page.text(", ")?;
    page.escape(review.effort.as_bytes(), false)?;
    page.markup(format_args!(
        " &middot; {}</span>",
        overrides::Utc(review.at_ms)
    ))?;
    page.text("</article>")?;
    let Ok(text) = review.load(page.admission, objects) else {
        return page.text("<p>Its text cannot be read.</p>");
    };
    if text.is_empty() {
        return Ok(());
    }
    let mark = page.body.len();
    let shown = page
        .text("<pre class=\"commit\"><span>")
        .and_then(|()| page.review_text(&text, true))
        .and_then(|()| page.text("</span></pre>"));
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
pub(super) fn stands(progress: Progress) -> Option<&'static str> {
    match progress {
        Progress::None => None,
        Progress::Spent => Some("No review until you ask: two rounds asked for a fix"),
        Progress::Wanted => Some("Review wanted"),
        Progress::Offline => Some("Review wanted: no reviewer online"),
        Progress::Reviewing => Some("Reviewing"),
        Progress::Failed => Some("Review failed"),
    }
}

/// The same in full, with the button that asks for one.
fn asked(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    progress: Progress,
    reviewed: bool,
) -> Render {
    let says = match progress {
        Progress::None if reviewed => "",
        Progress::None => "No agent has reviewed this push yet.",
        Progress::Spent => "Reviews of the two pushes before asked for a fix, so no agent reviews this one until you ask. You can also decide without one.",
        Progress::Wanted => "Review wanted. A reviewer takes it when it is free.",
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
    // Main may have moved since that page: show the PR as it is now.
    let now = connect(|db| opinion::prepared(db, &topic))?;
    Ok(now.map_or(After::Queue, |ticket| After::Pr(Id::Sha256(ticket))))
}

/// The PR's reviews: each reviewer's latest of this push, and the one
/// asked for, unless what is shown takes none.
pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    token: &[u8; 32],
    list: &[Review],
    gate: Gate,
    progress: Option<Progress>,
) -> Render {
    page.text("<h2 id=\"reviews\">Agents' reviews</h2>")?;
    match progress {
        Some(progress) => asked(page, token, progress, !list.is_empty())?,
        None => page.text("<p>Agents review whole branches, not a part of one.</p>")?,
    }
    let latest = || list.iter().filter(|r| r.latest);
    if !gate.allowed && latest().any(|r| r.verdict != Verdict::Wait) {
        page.text("<p>An approval below was for another result of this push. It does not count for this one, which needs a review of its own.</p>")?;
    }
    let mut room = PR_ROOM;
    for review in latest() {
        entry(page, objects, review, &mut room)?;
    }
    Ok(())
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
        entry(page, objects, review, &mut room)?;
    }
    Ok(())
}

/// What the reviews make a candidate wait for, in a few words.
pub(super) fn wants(gate: Gate) -> Option<&'static str> {
    if gate.wait && gate.again {
        Some("Needs you: reviews of two pushes in a row asked for a fix")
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
        "unchecked" | "running" | "canceled" | "await-record" => Some("its checks"),
        "fail" => Some("checks that pass"),
        _ => None,
    };
    let review = if gate.wait {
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
    let parts = [checks, review, Some(owner)];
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
    if gate.wait && gate.again {
        page.text(" Reviews of two pushes in a row asked for a fix, so nothing lands by itself until you approve again.")?;
    }
    page.text("</p>")
}

/// What landing by hand would go without.
pub(super) fn caution(page: &mut Page<'_, impl Reservations>, gate: Gate) -> Render {
    if gate.wait {
        page.text(
            "<p>A review asks for a fix first. Landing this now is recorded as against it.</p>",
        )
    } else if gate.missing() {
        page.text("<p>No agent's review covers this result. Landing it now is recorded as without one.</p>")
    } else {
        Ok(())
    }
}

/// How a landing stood to the reviews, for its history.
pub(super) fn landed(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<&'static str, Failure> {
    let mut said = "";
    db.query("landed", &[Arg::Value(Bytes(ticket))], |r| {
        said = match text(&r, 1)? {
            "none" => " No agent's review covered it.",
            "wait" => " An agent's review had asked for a fix.",
            "passed" => " An agent's review allowed it.",
            _ => "",
        };
        Ok(())
    })?;
    Ok(said)
}
