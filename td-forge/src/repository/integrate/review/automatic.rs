//! Landing when ready: the owner's standing approval, what a candidate
//! changes beyond it, and the pause (DESIGN.md, "Standing approval").
use super::*;
use opinion::wanted::Progress;
use standing::{Beyond, Consent, Mark, Pause, Place};

/// What keeps every approved branch from landing by itself.
pub(super) struct Switch<'a> {
    pub(super) pause: &'a Pause,
    pub(super) policy: standing::Policy,
}

/// The PR's own approval or override is the owner's to land; the
/// standing approval still covers what is pushed after it.
fn decided(state: &str) -> bool {
    matches!(state, "approved" | "overridden")
}

/// Where the branch stands in the line, if it does.
fn place(page: &mut Page<'_, impl Reservations>, mark: &Mark) -> Render {
    match mark.place {
        Place::Nth(n) => page.markup(format_args!("{} in line. ", history::Nth(n))),
        Place::Held | Place::Out => Ok(()),
    }
}

/// The names of branches as a sentence has them.
pub(super) fn names<'a>(
    page: &mut Page<'_, impl Reservations>,
    names: impl ExactSizeIterator<Item = &'a str>,
) -> Render {
    let last = names.len().saturating_sub(1);
    for (at, name) in names.enumerate() {
        page.text(match at {
            0 => "",
            _ if at == last => " and ",
            _ => ", ",
        })?;
        branch(page, name)?;
    }
    Ok(())
}

/// What the branch's group does.
fn together(page: &mut Page<'_, impl Reservations>, group: &group::Together) -> Render {
    let (did, then) = match group.check.state {
        "pass" => ("Passed", "; landing"),
        _ => ("Checking", ""),
    };
    page.markup(format_args!("{did} together with "))?;
    branch(page, &group.with)?;
    match group.more {
        0 => (),
        1 => page.text(" and 1 other")?,
        n => page.markup(format_args!(" and {n} others"))?,
    }
    page.text(then)
}

/// What landing a PR by hand does to the open group.
pub(super) fn cost(page: &mut Page<'_, impl Reservations>, open: &group::Open) -> Render {
    let minutes = checks::timestamp_ms().saturating_sub(open.at_ms) / 60_000;
    page.markup(format_args!(
        r#"<p id="group">{} PRs have been checked together for {minutes} min. Landing this one starts that check over.</p>"#,
        open.size
    ))
}

/// Why main lets nothing land by itself.
fn off(page: &mut Page<'_, impl Reservations>, policy: standing::Policy) -> Render {
    const NAME: &str = standing::POLICY;
    match policy {
        standing::Policy::Malformed(0) => {
            page.markup(format_args!("main's <code>{NAME}</code> is malformed"))
        }
        standing::Policy::Malformed(line) => page.markup(format_args!(
            "line {line} of main's <code>{NAME}</code> is malformed"
        )),
        _ => page.markup(format_args!("main has no <code>{NAME}</code> file")),
    }
}

/// What an approved branch waits for, in a few words. `state` is the PR's,
/// or why the push could not be prepared.
fn words(
    page: &mut Page<'_, impl Reservations>,
    mark: &Mark,
    switch: &Switch<'_>,
    state: &str,
) -> Result<bool, Error> {
    place(page, mark)?;
    if decided(state) {
        page.text(if switch.pause.paused {
            "Yours to land; automatic landing is paused"
        } else {
            "Yours to land; later pushes still land when ready"
        })?;
    } else if mark.consent.held {
        page.text("On hold: not checked and not landed")?;
        for run in &mark.consent.unseen {
            page.text(". You have not approved ")?;
            foreign(page, run, &mark.consent.topic)?;
        }
        if mark.consent.beyond {
            page.text(if mark.consent.unseen.is_empty() {
                ". It has too many commits to compare with what you approved. A release approves this version"
            } else {
                ". A release approves that too"
            })?;
        }
    } else if switch.pause.paused {
        page.text("Automatic landing is paused")?;
    } else if switch.policy != standing::Policy::Valid {
        page.text("Automatic landing is off: ")?;
        off(page, switch.policy)?;
    } else if let (true, Some(group)) = (mark.gate.allowed && !mark.gate.wait, &mark.group) {
        together(page, group)?;
    } else {
        let review = review(mark);
        let says = alone(mark, state, review);
        page.text(says)?;
        return Ok(review == Some(says));
    }
    Ok(false)
}

/// How the review stands that the candidate lacks.
fn review(mark: &Mark) -> Option<&'static str> {
    match mark.review {
        _ if !mark.gate.missing() => None,
        Progress::Reviewing => Some("Waiting for its review: an agent reads it now"),
        Progress::Offline => Some("Waiting for an agent's review: no reviewer is connected"),
        Progress::Failed => Some("Waiting for an agent's review: it failed twice, ask for another"),
        Progress::None | Progress::Wanted => Some("Waiting for an agent's review"),
    }
}

fn alone(mark: &Mark, state: &str, review: Option<&'static str>) -> &'static str {
    let failed = "Check failed: lands once a new push or a retry passes";
    let after = "Approved to land when ready, after the PR below";
    match (state, mark.waits.as_ref().map(|w| &w.check)) {
        ("conflict", _) => "Conflicts with main: lands once a push resolves that",
        ("clash", _) => "Conflicts with the PR below: lands once a push resolves that",
        ("waits", _) => after,
        ("nonlinear" | "headers" | "empty", _) => {
            "Its commits cannot be put on main: lands once a push changes that"
        }
        ("stale" | "landed" | "unprepared", _) => "Approved to land when ready: being prepared",
        _ if mark.part => "Only its first commits are selected: yours to land",
        _ if mark.gate.wait => "Waiting for a fix: a review asks for one",
        (_, Some(check)) if check.given_up() => GIVEN_UP,
        _ if mark.given_up => GIVEN_UP,
        ("fail", _) => failed,
        (_, Some(check)) if check.failed() => {
            "Check failed on the current main: lands once a new push or a retry passes"
        }
        ("stacked", _) => after,
        ("pass", waits) => match (review, waits) {
            (Some(review), _) => review,
            _ if mark.reviewing() => "Waiting for another review",
            _ if mark.consent.alone && waits.is_some() => ALONE,
            (_, Some(_)) => "Waiting for checks on the current main",
            _ => "Checks passed: lands in its turn",
        },
        _ => match review {
            Some(_) => "Lands when checks pass and an agent's review allows it",
            _ if mark.consent.alone => ALONE,
            _ => "Lands when checks pass",
        },
    }
}

const GIVEN_UP: &str =
    "Check ended twice without a result: lands once a new push or a retry passes";
const ALONE: &str = "Failed together with others; it is now checked by itself";

/// One change of a standing approval. It names the PR, whose branch says
/// what stands if this approval has ended meanwhile.
fn button(
    page: &mut Page<'_, impl Reservations>,
    consent: &Consent,
    name: &str,
    label: &str,
) -> Render {
    press(page, consent, &consent.ticket, name, label)
}

fn press(
    page: &mut Page<'_, impl Reservations>,
    consent: &Consent,
    ticket: &[u8; 32],
    name: &str,
    label: &str,
) -> Render {
    page.markup(format_args!(
        r#"<button name="{name}" value="{}.{}">{label}</button> "#,
        Id::Sha256(consent.id),
        Id::Sha256(*ticket)
    ))
}

/// The buttons that move a branch in the line. A release names the candidate
/// that the page shows.
fn moves(page: &mut Page<'_, impl Reservations>, mark: &Mark) -> Render {
    let consent = &mark.consent;
    if consent.held {
        let shown = mark.ticket.as_ref().unwrap_or(&consent.seen);
        return press(page, consent, shown, "release", "Release");
    }
    if !matches!(mark.place, Place::Nth(1)) {
        button(page, consent, "front", "Move to front")?;
    }
    button(page, consent, "hold", "Hold")
}

/// The queue row's line. Whether it says how the branch's review stands.
pub(super) fn note(
    page: &mut Page<'_, impl Reservations>,
    mark: &Mark,
    switch: &Switch<'_>,
    state: &str,
) -> Result<bool, Error> {
    page.text("<br>")?;
    words(page, mark, switch, state)
}

/// Whether the owner can approve an open PR from the queue: all of it is
/// prepared and not landed, and it is neither approved nor overridden for
/// them to land.
pub(super) fn offered(item: &queue::Item) -> bool {
    open(item)
        && item
            .prepared
            .as_ref()
            .is_some_and(|p| p.through == item.tip && p.state != "landed" && !decided(p.state))
}

/// Whether an open PR has no candidate to approve yet: its newest push, or
/// what is left of it after its first commits landed.
pub(super) fn early(item: &queue::Item) -> bool {
    open(item) && item.prepared.as_ref().is_none_or(|p| p.state == "landed")
}

fn open(item: &queue::Item) -> bool {
    item.disposition == "pending" && !is_draft(&item.name)
}

/// What the owner can do with a PR from the queue: approve it or, once it
/// is approved, cancel that. Anything else stays closed, away from the
/// button that is hit most.
pub(super) fn act(
    page: &mut Page<'_, impl Reservations>,
    item: &queue::Item,
    mark: Option<&Mark>,
    switch: &Switch<'_>,
) -> Render {
    if let Some(mark) = mark {
        page.text(r#"<form class="act" method="post" action="?">"#)?;
        button(page, &mark.consent, "cancel", "Cancel")?;
        page.text("<details><summary>Change its place</summary>")?;
        moves(page, mark)?;
        return page.text("</details></form>");
    }
    let Some(p) = item.prepared.as_ref().filter(|_| offered(item)) else {
        return Ok(());
    };
    if switch.policy != standing::Policy::Valid {
        return Ok(());
    }
    page.text(r#"<form class="act" method="post" action="?">"#)?;
    stand(page, &p.ticket, p.result)?;
    page.markup(format_args!(
        r#"<input type="hidden" name="on" value="{QUEUE}"></form>"#
    ))
}

/// Where an approval's form was, if not on the PR's page.
const QUEUE: &str = "queue";

fn stand(page: &mut Page<'_, impl Reservations>, token: &[u8; 32], result: Id) -> Render {
    page.markup(format_args!(
        r#"<button name="stand" value="{}.{result}">Land when ready</button>"#,
        Id::Sha256(*token)
    ))
}

fn approval(page: &mut Page<'_, impl Reservations>, consent: &Consent) -> Render {
    page.escape(consent.actor.as_bytes(), false)?;
    page.markup(format_args!(", {}", overrides::Utc(consent.at_ms)))
}

/// The PR page's note on its branch's standing approval.
pub(super) fn panel(
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
    mark: &Mark,
    switch: &Switch<'_>,
    state: &str,
) -> Render {
    let key = Id::Sha256(*token);
    page.text(r#"<div class="overview" id="standing"><strong>"#)?;
    words(page, mark, switch, state)?;
    page.text("</strong><p>Approved to land when ready by ")?;
    approval(page, &mark.consent)?;
    page.text(". That lasts, whatever is pushed, until the PR lands, its branch is deleted or you end it.")?;
    if !mark.same {
        page.markup(format_args!(
            r#" <a href="?since={key}">What changed since you approved</a>"#
        ))?;
    }
    page.text("</p>")?;
    page.text(r#"<form method="post" action="?">"#)?;
    moves(page, mark)?;
    button(page, &mark.consent, "cancel", "Cancel automatic landing")?;
    page.text("</form>")?;
    page.text("</div>")
}

/// Whether the decision can offer "Land when ready".
pub(super) enum Offer {
    /// A standing approval already covers this PR, or it needs none.
    No,
    /// Main has no valid policy, so nothing would land by itself.
    Off(standing::Policy),
    Yes {
        paused: bool,
    },
}

/// Why the decision does not just offer to land the PR now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    /// Its checks have not passed.
    Unpassed,
    /// They did, though not on this result.
    Merged,
    /// They did, but agents' reviews do not allow it by itself.
    Reviews,
}

impl Offer {
    pub(super) fn show(
        &self,
        page: &mut Page<'_, impl Reservations>,
        token: &[u8; 32],
        result: Id,
        why: Why,
    ) -> Render {
        match self {
            Self::No if why != Why::Unpassed => Ok(()),
            Self::No => page.text("<p>Approval requires passing checks.</p>"),
            Self::Off(policy) => {
                page.text(match why {
                    Why::Merged => "<p>Rebase the branch onto main to have the result checked. Automatic landing is off: ",
                    Why::Unpassed => "<p>Approval requires passing checks. Automatic landing is off: ",
                    Why::Reviews => "<p>Automatic landing is off: ",
                })?;
                off(page, *policy)?;
                page.text(".</p>")
            }
            Self::Yes { paused } => {
                page.text(r#"<form method="post" action="?">"#)?;
                stand(page, token, result)?;
                page.text("</form><p>Approves this branch once and for all. It lands by itself when its newest push passes its checks and an agent's review allows that push. Whatever is pushed meanwhile lands too, without asking you again.</p>")?;
                if *paused {
                    page.text("<p>Automatic landing is paused, so it waits until you resume it on the queue.</p>")?;
                }
                Ok(())
            }
        }
    }
}

/// The queue's switch for all automatic landing, and whether main allows it.
pub(super) fn switch(page: &mut Page<'_, impl Reservations>, switch: &Switch<'_>) -> Render {
    let pause = switch.pause;
    if switch.policy != standing::Policy::Valid {
        page.text("<p>Automatic landing is off, so no PR can be approved to land when ready: ")?;
        off(page, switch.policy)?;
        page.text(".</p>")?;
    }
    let (name, value, label) = if pause.paused {
        page.text(
            r#"<div class="overview" id="automatic"><strong>Automatic landing is paused</strong> (by "#,
        )?;
        page.escape(pause.actor.as_bytes(), false)?;
        page.markup(format_args!(", {})", overrides::Utc(pause.at_ms)))?;
        ("resume", pause.version, "Resume automatic landing")
    } else {
        page.text(r#"<div id="automatic">"#)?;
        ("pause", 0, "Pause automatic landing")
    };
    page.markup(format_args!(
        r#"<form method="post" action="?"><button name="{name}" value="{value}">{label}</button></form></div>"#
    ))
}

/// The approval and the PR a form names.
fn named(value: &str) -> Result<([u8; 32], [u8; 32]), Failure> {
    let (id, ticket) = value.split_once('.').ok_or(Failure::Usage)?;
    Ok((checks::digest(id)?, checks::digest(ticket)?))
}

/// The queue at a candidate's branch. What was asked for is done, so the
/// top of the queue has to do if the name cannot be read.
fn row(path: &Path, ticket: &[u8; 32]) -> After {
    match standing::topic(path, ticket) {
        Ok(Some(topic)) => After::Row(Spot::of(topic.as_str())),
        _ => After::Queue,
    }
}

/// Apply an approval, a change of the line, a cancellation, a pause or a
/// resumption.
/// `None` for any other form. A refusal says what stands now.
pub(super) fn submit(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    requested: &mut Target,
    body: &str,
) -> Result<Option<After>, Failure> {
    let stale = |e: &Failure| matches!(e, Failure::Refs(refs::Error::Stale));
    let (action, value) = body.split_once('=').ok_or(Failure::Usage)?;
    match action {
        // It binds the branch by the candidate the owner saw, and not how
        // far that candidate's checks have come or what was pushed since.
        "stand" => {
            // The queue's button leads back to the queue.
            let (value, queue) = match value.split_once("&on=") {
                Some((value, QUEUE)) => (value, true),
                Some(_) => return Err(Failure::Usage),
                None => (value, false),
            };
            let (ticket, result) = value.split_once('.').ok_or(Failure::Usage)?;
            let token = standing::seen(ticket, result)?;
            let key = Id::Sha256(token);
            *requested = Target::Ticket(key);
            match standing::create(admission, path, &token, result, actor)? {
                Ok(given) => {
                    return Ok(Some(match given.page {
                        Some(ticket) if !queue => After::Pr(Id::Sha256(ticket)),
                        _ => After::Row(Spot::of(&given.topic)),
                    }));
                }
                Err(refused) => {
                    *requested = Target::Notice(refused.why(), Some(key));
                    return Err(refs::Error::Stale.into());
                }
            }
        }
        "cancel" => {
            let (id, ticket) = named(value)?;
            let key = Id::Sha256(ticket);
            *requested = Target::Ticket(key);
            if let Err(e) = standing::cancel(path, &id, actor) {
                if stale(&e) {
                    let landed = standing::ended_by_landing(path, &id, &ticket);
                    let text = match (landed, standing::mark_of(admission, path, &ticket)) {
                        (_, Ok(Some(_))) => "A later approval replaced this one and still stands. Cancel that one instead.",
                        (Ok(true), Ok(None)) => "The PR has just landed, so there is nothing left to cancel.",
                        (Ok(false), Ok(None)) => "This approval had already ended. The branch has none left to land it when ready.",
                        // Claim nothing about what could not be read.
                        _ => "This approval had already ended. Check the queue for a later one.",
                    };
                    *requested = Target::Notice(text, Some(key));
                }
                return Err(e);
            }
            return Ok(Some(row(path, &ticket)));
        }
        "front" | "hold" | "release" => {
            let (id, ticket) = named(value)?;
            let key = Id::Sha256(ticket);
            *requested = Target::Ticket(key);
            let done = match action {
                "front" => standing::front(path, &id),
                "hold" => standing::hold(path, &id),
                _ => standing::release(admission, path, &id, Some(&ticket)),
            };
            if let Err(e) = done {
                if stale(&e) {
                    let text = "That had been done already, or the approval has ended. Check the queue for where the PR stands.";
                    *requested = Target::Notice(text, Some(key));
                }
                return Err(e);
            }
            return Ok(Some(row(path, &ticket)));
        }
        // Stopping is always safe, so a pause binds nothing it was shown.
        "pause" => {
            if value != "0" {
                return Err(Failure::Usage);
            }
            standing::pause_landing(path, actor)?;
        }
        "resume" => {
            let version = revision_number(value)?;
            if let Err(e) = standing::resume_landing(path, Some(version), actor) {
                if stale(&e) {
                    let text = if connect(standing::pause)?.paused {
                        "Automatic landing was paused again since that page was shown. It is still paused."
                    } else {
                        "Automatic landing had already been resumed. It is on."
                    };
                    *requested = Target::Notice(text, None);
                }
                return Err(e);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(After::Queue))
}

// One file's changes leave room for this much after them.
const ENDING: usize = 4 << 10;
// A listed file's anchor where its section is cut.
const ANCHOR: usize = 32;
// Once the page holds this much, its lists of files stop.
const LIST: usize = 1 << 20;

/// What the candidate holds beyond what the owner approved, file by file,
/// or with `&file=FILE` what of one file its view shows.
pub(super) fn since<A: Reservations>(
    page: &mut Page<'_, A>,
    path: &Path,
    token: &[u8; 32],
    one: Option<(usize, lines::View)>,
) -> Result<(), Failure> {
    let key = Id::Sha256(*token);
    let Some((topic, mark)) = standing::mark_of(page.admission, path, token)? else {
        return Err(refs::Error::Stale.into());
    };
    page.text(r#"<div class="row"><h1>"#)?;
    branch(page, &topic)?;
    page.markup(format_args!(
        r#"</h1></div><div class="tools"><a href="?pr={key}">PR</a><a href="?history={key}">Decision history</a></div><h2>What changed since you approved</h2><p>Approved to land when ready by "#
    ))?;
    approval(page, &mark.consent)?;
    page.text(". This compares the PR with that change replayed onto the PR's main, so what main itself changed is left out. It holds nothing up.</p>")?;
    let admission = page.admission;
    standing::beyond(admission, path, &mark.consent, token, |beyond| {
        let (deltas, fresh, contents) = match beyond {
            Beyond::Nothing => {
                return Ok(page.text("<p>Nothing: these are the commits you approved.</p>")?);
            }
            Beyond::Unknown => {
                page.markup(format_args!(
                    r#"<p>The forge kept no copy of what you approved, since main or the branch had already moved on when you did, or it was too large. <a href="?pr={key}">Review the whole PR</a>.</p>"#
                ))?;
                return Ok(());
            }
            Beyond::Below => {
                page.markup(format_args!(
                    r#"<p>The PR below it has changed since you approved, so there is nothing to compare with. <a href="?pr={key}">Review the whole PR</a>.</p>"#
                ))?;
                return Ok(());
            }
            Beyond::Moved(file) => {
                match file {
                    Some(file) => {
                        page.text("<p>Main has changed <bdi>")?;
                        page.review_text(file, false)?;
                        page.text("</bdi> too")?;
                    }
                    None => page.text("<p>Main was rewritten")?,
                }
                page.markup(format_args!(
                    r#" since you approved, so there is nothing to compare with. <a href="?pr={key}">Review the whole PR</a>.</p>"#
                ))?;
                return Ok(());
            }
            Beyond::Files {
                deltas,
                fresh,
                contents,
            } => (deltas, fresh, contents),
        };
        if let Some((file, view)) = one {
            let i = file.checked_sub(1).ok_or(Failure::Usage)?;
            let delta = deltas.get(i).ok_or(Failure::Usage)?;
            page.markup(format_args!(
                r#"<p><a href="?since={key}#f{file}">All that changed since you approved</a></p>"#
            ))?;
            let mut budget = stat::PageBudget::for_changes();
            return section(page, delta, contents, &mut budget, key, (file, Some(view)));
        }
        if deltas.is_empty() {
            page.text("<p>Every file is as you approved it")?;
            page.text(if fresh.is_empty() {
                ", and every commit changes and says what one you approved did"
            } else {
                ", but not every commit is one you approved"
            })?;
            page.text(".</p>")?;
            order(page, key)?;
            return commits(page, fresh, key);
        }
        order(page, key)?;
        commits(page, fresh, key)?;
        let listed = list(page, deltas)?;
        let mut budget = stat::PageBudget::for_changes();
        for (i, delta) in deltas.iter().enumerate() {
            let start = page.body.len();
            let shown = section(page, delta, contents, &mut budget, key, (i + 1, None));
            let rest = ENDING.saturating_add(listed.saturating_mul(ANCHOR));
            let full = page.body.len().saturating_add(rest) > crate::html::MAX_PAGE;
            match shown {
                Ok(()) if !full => {}
                Ok(()) | Err(Failure::Pack(Error::Limit)) => {
                    page.body.truncate(start);
                    let left = deltas.len().saturating_sub(i);
                    let s = if left == 1 { "" } else { "s" };
                    // The list's links to the files left out lead here.
                    for file in i..listed {
                        page.markup(format_args!("<i id=\"f{}\"></i>", file + 1))?;
                    }
                    page.markup(format_args!(
                        r##"<p class="cut">The changes of the last {left} file{s} in <a href="#files">the list</a> are not shown: a page holds at most 2 MiB. <a href="?since={key}&amp;file={}">Open the first by itself</a>, or see <a href="?pr={key}">the PR</a>, which compares its files with main.</p>"##,
                        i + 1
                    ))?;
                    break;
                }
                Err(other) => return Err(other),
            }
        }
        Ok(())
    })
}

/// One file with what happened to it.
fn entry(page: &mut Page<'_, impl Reservations>, change: &Change<'_>) -> Render {
    page.review_text(change.path, false)?;
    page.text("</bdi></a> ")?;
    change.describe(page, change.status)?;
    page.text("</li>")
}

fn order(page: &mut Page<'_, impl Reservations>, key: Id) -> Render {
    page.markup(format_args!(
        r##"<p>The order of commits, their dates and who committed them are not compared: <a href="?pr={key}#commits">see the PR's commits</a>.</p>"##
    ))
}

/// The commits that are not approved ones, each with its subject and the
/// files it changes. Main keeps them all, so what a later one undoes
/// shows too.
fn commits(
    page: &mut Page<'_, impl Reservations>,
    fresh: &[standing::Fresh<'_>],
    key: Id,
) -> Result<(), Failure> {
    if fresh.is_empty() {
        return Ok(());
    }
    page.text("<h3>Commits you have not approved</h3><ul class=\"files\">")?;
    for commit in fresh {
        if page.body.len() >= LIST / 2 {
            page.text("<li>More commits are not listed.</li>")?;
            break;
        }
        let at = commit.step.at;
        page.markup(format_args!(
            "<li><a href=\"?pr={key}&amp;commit={at}\">Commit {at}: <bdi>"
        ))?;
        let _cut = diff::excerpt(page, diff::subject(commit.step.subject()))?;
        page.text("</bdi></a> by <bdi>")?;
        let _cut = diff::excerpt(page, commit.step.author().unwrap_or("(no text author)"))?;
        page.text("</bdi>")?;
        if let Some(what) = commit.reworded() {
            page.markup(format_args!(
                ", changes what one you approved did, under another {what}.</li>"
            ))?;
            continue;
        }
        let changes = commit.step.changes(page.admission)?;
        if changes.is_empty() {
            page.text(", changes no files.</li>")?;
            continue;
        }
        page.text("<ul>")?;
        for change in &changes {
            if page.body.len() >= LIST / 2 {
                page.text("<li>More files are not listed.</li>")?;
                break;
            }
            page.markup(format_args!(
                "<li><a href=\"?pr={key}&amp;commit={at}\"><bdi>"
            ))?;
            entry(page, change)?;
        }
        page.text("</ul></li>")?;
    }
    Ok(page.text("</ul>")?)
}

/// Every differing file with what happened to it, linking its section.
/// Returns how many it lists.
fn list(
    page: &mut Page<'_, impl Reservations>,
    deltas: &[standing::Delta<'_>],
) -> Result<usize, Error> {
    page.text("<h3 id=\"files\">Files</h3><ul class=\"files\">")?;
    let mut listed = 0;
    for delta in deltas {
        if page.body.len() >= LIST {
            break;
        }
        listed += 1;
        page.markup(format_args!("<li><a href=\"#f{listed}\"><bdi>"))?;
        entry(
            page,
            &Change::between(delta.path, delta.expected, delta.actual),
        )?;
    }
    page.text("</ul>")?;
    let left = deltas.len().saturating_sub(listed);
    if left > 0 {
        let s = if left == 1 { "" } else { "s" };
        page.markup(format_args!("<p>{left} more file{s} not listed.</p>"))?;
    }
    Ok(listed)
}

fn section(
    page: &mut Page<'_, impl Reservations>,
    delta: &standing::Delta<'_>,
    contents: &mut dyn standing::Contents,
    budget: &mut stat::PageBudget,
    key: Id,
    (file, view): (usize, Option<lines::View>),
) -> Result<(), Failure> {
    let (old, new) = (delta.expected, delta.actual);
    page.markup(format_args!(
        "<section class=\"file\" id=\"f{file}\"><h3><a href=\"#f{file}\"><bdi>"
    ))?;
    page.review_text(delta.path, false)?;
    page.text("</bdi></a>")?;
    let link = lines::File::Since { key, file };
    if view.is_none() {
        page.markup(format_args!(
            " <a class=\"view\" href=\"{link}\">View file</a>"
        ))?;
    }
    page.text("</h3><p>")?;
    let change = Change::between(delta.path, old, new);
    change.describe(page, change.status)?;
    page.text("</p>")?;
    let blob = |side: Side<'_>| !matches!(side.mode, "000000" | "160000");
    let mut read = |side: Side<'_>| {
        if blob(side) {
            contents.read(side.id)
        } else {
            Ok(Some(Vec::new()))
        }
    };
    if change.submodule(page)? && !blob(old) && !blob(new) {
        // The two IDs are the whole change.
    } else if old.id == new.id {
        page.text("<p>Same content.</p>")?;
    } else if !budget.open() {
        lines::spent(page, link)?;
    } else if let (Some(before), Some(after)) = (read(old)?, read(new)?) {
        budget.charge(before.len().saturating_add(after.len()));
        match view {
            Some(view) => {
                lines::show(page, &before, &after, link, view)?;
            }
            None => lines::section(page, &before, &after, budget, link)?,
        }
    } else {
        page.text("<p>Not compared: the forge no longer holds the text you approved, or it was too large to keep. The PR shows the file against main.</p>")?;
    }
    Ok(page.text("</section>")?)
}

// What `consents_on` returns at most.
const RECENT: usize = 8;

/// History's record of the standing approvals given on this PR. Whether
/// there are any.
pub(super) fn history(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
) -> Result<bool, Failure> {
    let epoch = db.ready.store_epoch;
    let mut count = 0;
    db.query("consents_on", &[Arg::Value(Bytes(token))], |r| {
        if count == 0 {
            page.text("<h2>Approved to land when ready</h2><ul>")?;
        }
        count += 1;
        page.text("<li>By ")?;
        page.escape(text(&r, 0)?.as_bytes(), false)?;
        page.markup(format_args!(", {}. ", overrides::Utc(number(&r, 1)?)))?;
        match text(&r, 2)? {
            "canceled" => {
                page.text("Canceled by ")?;
                page.escape(text(&r, 3)?.as_bytes(), false)?;
                page.markup(format_args!(", {}.", overrides::Utc(number(&r, 4)?)))?;
            }
            "replaced" => page.text("Replaced by a later approval.")?,
            "decision" => page.text("Ended by a later decision.")?,
            "landed" => page.text("Ended by a landing.")?,
            "removed" => page.text("Ended when the branch was removed or replaced.")?,
            "main-set" => page.text("Ended when the branch became main.")?,
            "waits" => {
                page.text("Ended when reviews of two pushes in a row had asked for a fix.")?
            }
            "-" if bytes::<16>(&r, 5)? != epoch => page.text("Ended by a restore.")?,
            "-" => page.text("Active.")?,
            _ => return Err(invalid().into()),
        }
        Ok(page.text("</li>")?)
    })?;
    if count > 0 {
        page.text("</ul>")?;
    }
    if count == RECENT {
        page.markup(format_args!(
            "<p>Only the latest {RECENT} approvals of this PR are listed.</p>"
        ))?;
    }
    Ok(count > 0)
}

/// History's outcome line for a candidate the forge landed by itself.
/// Whether it did.
pub(super) fn landed(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    token: &[u8; 32],
) -> Result<bool, Failure> {
    let mut found = false;
    standing::landed(db, token, |by| {
        found = true;
        page.text(r#"<p class="overview"><strong>Landed automatically</strong> under "#)?;
        page.escape(by.actor.as_bytes(), false)?;
        let when = overrides::Utc(by.approved_ms);
        if by.ticket == *token {
            page.markup(format_args!("'s approval of {when}"))?;
        } else {
            page.markup(format_args!(
                r#"'s approval of <a href="?history={}">an earlier push</a>, {when},"#,
                Id::Sha256(by.ticket)
            ))?;
        }
        Ok(page.text(" as ")?)
    })?;
    Ok(found)
}

/// The other branches a landed one was checked with, and that check.
/// Whether there were any.
pub(super) fn checked(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    ticket: &[u8; 32],
) -> Result<bool, Failure> {
    let Some((members, check)) = group::of_landing(page.admission, db, ticket)? else {
        return Ok(false);
    };
    page.text(" Checked together: ")?;
    names(page, members.iter().map(|m| m.topic.as_str()))?;
    if let Some(job) = check.job {
        page.markup(format_args!(
            r#" (<a href="?log={}">log</a>)"#,
            Id::Sha256(job)
        ))?;
    }
    page.text(".")?;
    Ok(true)
}
