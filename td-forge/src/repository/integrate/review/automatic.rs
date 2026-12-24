//! Landing when ready: the owner's standing approval, what a candidate
//! changes beyond it, and the pause (DESIGN.md, "Standing approval").
use super::*;
use standing::{Basis, Beyond, Consent, Mark, Pause, Place, Verdict, Weight};

/// A count of changed lines, which long ones raise.
struct About(u64);

impl std::fmt::Display for About {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = if self.0 == 1 { "" } else { "s" };
        write!(f, "about {} line{s}", self.0)
    }
}

/// Why a candidate needs the owner, in a few words. A commit can decide
/// while every file is as approved, so each reason says which did.
struct Needs<'a>(&'a Weight);

impl std::fmt::Display for Needs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Needs you: ")?;
        let said = self.0.path.is_empty();
        let files = self.0.basis == Basis::Result;
        if self.0.basis == Basis::Rewrite {
            f.write_str("the files are as you approved, but ")?;
        }
        f.write_str(match self.0.verdict {
            Verdict::Lines => {
                let about = About(self.0.lines);
                return match self.0.basis {
                    Basis::Result => write!(f, "{about} changed since you approved"),
                    Basis::Commits | Basis::Rewrite => write!(f, "{about} {FRESH}"),
                };
            }
            Verdict::Files if files => "many files changed since you approved",
            Verdict::Files => "commits you have not approved change many files",
            Verdict::Untouched if files => "a file outside what you approved changed",
            Verdict::Untouched => {
                "a commit you have not approved changes a file outside what you approved"
            }
            Verdict::Protected if files => "a protected file changed since you approved",
            Verdict::Protected => "a commit you have not approved changes a protected file",
            Verdict::Text if files => "protected code changed since you approved",
            Verdict::Text => "a commit you have not approved changes protected code",
            Verdict::Long if files => "a very long line changed since you approved",
            Verdict::Long if said => "a commit message you have not approved has a very long line",
            Verdict::Long => "a commit you have not approved changes a very long line",
            Verdict::Removed if files => "lines were removed from a test you did not see",
            Verdict::Removed => {
                "a commit you have not approved removes lines from a test you did not see"
            }
            Verdict::Contents if files => {
                "a binary file, or one too large to compare, changed since you approved"
            }
            Verdict::Contents if said => {
                "a commit message you have not approved cannot be compared"
            }
            Verdict::Contents => {
                "a commit you have not approved changes a binary file, or one too large to compare"
            }
            Verdict::Mode if files => "a file's type or mode changed since you approved",
            Verdict::Mode => "a commit you have not approved changes a file's type or mode",
            Verdict::Author => "a commit names a different author than you approved",
            Verdict::Empty => "a commit you have not approved changes no files",
            Verdict::Moved if said => "main was rewritten since you approved",
            Verdict::Moved => "main changed a file you approved",
            Verdict::Policy => "main has no valid landing policy",
            Verdict::Minor | Verdict::Unreadable => "the changes could not be compared",
        })
    }
}

/// What a count of lines in commits says of them.
const FRESH: &str = "are in commits you have not approved, messages included";

/// Whether the page of what changed has anything to compare.
fn compares(mark: &Mark) -> bool {
    let verdict = mark.weight.as_ref().map(|w| w.verdict);
    !mark.same && !matches!(verdict, Some(Verdict::Moved | Verdict::Unreadable))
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

/// A standing approval's state in a few words.
fn words(
    page: &mut Page<'_, impl Reservations>,
    mark: &Mark,
    pause: &Pause,
    state: &str,
) -> Render {
    place(page, mark)?;
    match &mark.weight {
        _ if decided(state) && pause.paused => {
            page.text("Yours to land; automatic landing is paused")
        }
        _ if decided(state) => page.text("Yours to land; later pushes still land when ready"),
        Some(weight) if mark.asks() => page.markup(format_args!("{}", Needs(weight))),
        _ if mark.consent.held => page.text("On hold: not checked and not landed"),
        _ if pause.paused => page.text("Automatic landing is paused"),
        _ if mark.gate.wait => page.text("Waiting for a fix: a review asks for one"),
        None if !mark.same => page.text("Comparing with what you approved"),
        _ if mark.reviewing() => page.text("Waiting for its review"),
        _ => match &mark.group {
            Some(group) => together(page, group),
            None => page.text(alone(mark, state)),
        },
    }
}

fn alone(mark: &Mark, state: &str) -> &'static str {
    if mark.given_up || mark.waits.as_ref().is_some_and(|w| w.check.given_up()) {
        return "Check ended twice without a result: lands once a new push or a retry passes";
    }
    match (mark.waits.as_ref().map(|w| w.check.state), state) {
        (Some("fail"), _) => {
            "Check failed on the current main: lands once a new push or a retry passes"
        }
        (None, "fail") => "Check failed: lands once a new push or a retry passes",
        (None, "pass") if mark.gate.missing() => "Waiting for an agent's review",
        _ if mark.gate.missing() => "Lands when checks pass and an agent's review allows it",
        _ if mark.consent.alone => "Failed together with others; it is now checked by itself",
        (Some(_), _) => "Waiting for checks on the current main",
        _ => "Lands when checks pass",
    }
}

/// What the owner can do with a standing approval. The form names the PR,
/// whose branch says what stands if this approval has ended meanwhile.
fn form(page: &mut Page<'_, impl Reservations>, mark: &Mark, cancel: bool) -> Render {
    let consent = &mark.consent;
    let first = matches!(mark.place, Place::Nth(1));
    let buttons = [
        ("front", "Move to front", !first && !consent.held),
        ("hold", "Hold", !consent.held),
        ("release", "Release", consent.held),
        ("cancel", "Cancel automatic landing", cancel),
    ];
    page.text(r#"<form method="post" action="?">"#)?;
    for (name, label, _) in buttons.iter().filter(|(.., shown)| *shown) {
        page.markup(format_args!(
            r#"<button name="{name}" value="{}.{}">{label}</button> "#,
            Id::Sha256(consent.id),
            Id::Sha256(consent.ticket)
        ))?;
    }
    page.text("</form>")
}

/// The queue row's line, with a way to cancel where the row's own state
/// or the lack of a PR page would hide one.
pub(super) fn note(
    page: &mut Page<'_, impl Reservations>,
    mark: &Mark,
    pause: &Pause,
    state: &str,
    linked: bool,
) -> Render {
    page.text("<br>")?;
    if linked {
        words(page, mark, pause, state)?;
        if mark.asks() && !decided(state) {
            return Ok(());
        }
    } else if mark.consent.held {
        page.text("On hold: not checked and not landed")?;
    } else {
        page.text("Approved to land when ready")?;
    }
    form(page, mark, decided(state) || !linked)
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
    pause: &Pause,
    state: &str,
) -> Render {
    let key = Id::Sha256(*token);
    page.text(r#"<div class="overview" id="standing"><strong>"#)?;
    words(page, mark, pause, state)?;
    page.text("</strong>")?;
    let weight = mark.weight.as_ref();
    if let Some(weight) = weight.filter(|w| !decided(state) && !w.path.is_empty()) {
        page.text(": <bdi>")?;
        page.review_text(&weight.path, false)?;
        page.text("</bdi>")?;
    }
    page.text("<p>Approved to land when ready by ")?;
    approval(page, &mark.consent)?;
    page.text(".")?;
    if let Some(weight) = mark.weight.as_ref().filter(|w| !mark.asks() && w.lines > 0) {
        let about = About(weight.lines);
        match weight.basis {
            Basis::Result => page.markup(format_args!(" Since then {about} changed."))?,
            Basis::Commits => page.markup(format_args!(" Since then, {about} {FRESH}."))?,
            Basis::Rewrite => page.markup(format_args!(
                " The files are as approved, but {about} {FRESH}."
            ))?,
        }
    }
    if compares(mark) {
        page.markup(format_args!(
            r#" <a href="?since={key}">What changed since you approved</a>"#
        ))?;
    }
    page.text("</p>")?;
    form(page, mark, true)?;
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
        /// Landing by itself needs an agent's review too.
        reviewed: bool,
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
        const NAME: &str = standing::POLICY;
        match self {
            Self::No if why != Why::Unpassed => Ok(()),
            Self::No => page.text("<p>Approval requires passing checks.</p>"),
            Self::Off(policy) => {
                page.text(match why {
                    Why::Merged => "<p>Rebase the branch onto main to have the result checked. Automatic landing is off: ",
                    Why::Unpassed => "<p>Approval requires passing checks. Automatic landing is off: ",
                    Why::Reviews => "<p>Automatic landing is off: ",
                })?;
                match policy {
                    standing::Policy::Malformed(0) => {
                        page.markup(format_args!("main's <code>{NAME}</code> is malformed.</p>"))
                    }
                    standing::Policy::Malformed(line) => page.markup(format_args!(
                        "line {line} of main's <code>{NAME}</code> is malformed.</p>"
                    )),
                    _ => page.markup(format_args!("main has no <code>{NAME}</code> file.</p>")),
                }
            }
            Self::Yes { paused, reviewed } => {
                let review = if *reviewed {
                    " and an agent's review allows it"
                } else {
                    ""
                };
                page.markup(format_args!(
                    r#"<form method="post" action="?"><button name="stand" value="{}.{result}">Land when ready</button></form><p>Approves this PR now. It lands by itself once its checks pass{review}, with any minor fixes pushed meanwhile. Any other change comes back to you.</p>"#,
                    Id::Sha256(*token)
                ))?;
                if *paused {
                    page.text("<p>Automatic landing is paused, so it waits until you resume it on the queue.</p>")?;
                }
                Ok(())
            }
        }
    }
}

/// The queue's switch for all automatic landing.
pub(super) fn switch(page: &mut Page<'_, impl Reservations>, pause: &Pause) -> Render {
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

/// Apply a change of the line, a cancellation, a pause or a resumption.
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
        }
        "front" | "hold" | "release" => {
            let (id, ticket) = named(value)?;
            let key = Id::Sha256(ticket);
            *requested = Target::Ticket(key);
            let done = match action {
                "front" => standing::front(path, &id),
                _ => standing::hold(path, &id, action == "hold"),
            };
            if let Err(e) = done {
                if stale(&e) {
                    let text = "That had been done already, or the approval has ended. Check the queue for where the PR stands.";
                    *requested = Target::Notice(text, Some(key));
                }
                return Err(e);
            }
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

/// What the candidate holds beyond what the owner approved, file by file.
pub(super) fn since<A: Reservations>(
    page: &mut Page<'_, A>,
    path: &Path,
    token: &[u8; 32],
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
    page.text(". This compares the PR with that change replayed onto the PR's main, so what main itself changed is left out.</p>")?;
    if let Some(weight) = mark.weight.as_ref().filter(|_| mark.asks()) {
        page.markup(format_args!("<p><strong>{}</strong></p>", Needs(weight)))?;
    }
    let admission = page.admission;
    standing::beyond(admission, path, &mark.consent, token, |_, beyond| {
        let (deltas, fresh, contents) = match beyond {
            Beyond::Nothing => {
                return Ok(page.text("<p>Nothing: these are the commits you approved.</p>")?);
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
                ..
            } => (deltas, fresh, contents),
        };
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
            let shown = section(page, delta, contents, &mut budget, i + 1);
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
                        r##"<p class="cut">The changes of the last {left} file{s} in <a href="#files">the list</a> are not shown: a page holds at most 2 MiB. <a href="?pr={key}">The PR</a> compares its files with main.</p>"##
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
    file: usize,
) -> Result<(), Failure> {
    let (old, new) = (delta.expected, delta.actual);
    page.markup(format_args!(
        "<section class=\"file\" id=\"f{file}\"><h3><a href=\"#f{file}\"><bdi>"
    ))?;
    page.review_text(delta.path, false)?;
    page.text("</bdi></a></h3><p>")?;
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
        page.text(SPENT)?;
    } else if let (Some(before), Some(after)) = (read(old)?, read(new)?) {
        budget.charge(before.len().saturating_add(after.len()));
        if before.is_empty() && after.is_empty() {
            page.text("<p>An empty file.</p>")?;
        } else {
            lines::hunks_saying(page, &before, &after, budget, file, REPLACED, SPENT)?;
        }
    } else {
        page.text("<p>Not compared: a side is too large, or the forge no longer holds it. The PR shows the file against main.</p>")?;
    }
    Ok(page.text("</section>")?)
}

// This page has no page per file; the PR compares with main instead.
const SPENT: &str =
    "<p>Not shown: this page's comparison budget is spent. The PR shows the file against main.</p>";
const REPLACED: &str =
    "<p>Too large a change to compare line by line. The PR shows the file against main.</p>";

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_and_a_reason_read_as_sentences() {
        let says = |verdict, basis, lines, path: &str| {
            let path = path.as_bytes().to_vec();
            let weight = Weight {
                verdict,
                basis,
                lines,
                path,
            };
            Needs(&weight).to_string()
        };
        for (verdict, basis, lines, path, expected) in [
            (Verdict::Lines, Basis::Result, 312, "", "about 312 lines changed since you approved"),
            (Verdict::Lines, Basis::Result, 1, "", "about 1 line changed since you approved"),
            (
                Verdict::Lines,
                Basis::Commits,
                312,
                "",
                "about 312 lines are in commits you have not approved, messages included",
            ),
            (
                Verdict::Lines,
                Basis::Rewrite,
                312,
                "",
                "the files are as you approved, but about 312 lines are in commits you have not approved, messages included",
            ),
            (
                Verdict::Protected,
                Basis::Result,
                0,
                "x",
                "a protected file changed since you approved",
            ),
            (
                Verdict::Protected,
                Basis::Rewrite,
                0,
                "x",
                "the files are as you approved, but a commit you have not approved changes a protected file",
            ),
            (
                Verdict::Protected,
                Basis::Commits,
                0,
                "x",
                "a commit you have not approved changes a protected file",
            ),
            (
                Verdict::Author,
                Basis::Rewrite,
                0,
                "",
                "the files are as you approved, but a commit names a different author than you approved",
            ),
            (
                Verdict::Long,
                Basis::Commits,
                0,
                "",
                "a commit message you have not approved has a very long line",
            ),
            (
                Verdict::Long,
                Basis::Commits,
                0,
                "x",
                "a commit you have not approved changes a very long line",
            ),
            (Verdict::Policy, Basis::Result, 0, "", "main has no valid landing policy"),
            (Verdict::Moved, Basis::Result, 0, "", "main was rewritten since you approved"),
            (Verdict::Moved, Basis::Result, 0, "x", "main changed a file you approved"),
        ] {
            assert_eq!(
                says(verdict, basis, lines, path),
                format!("Needs you: {expected}")
            );
        }
        // No reason a commit gives speaks of what changed since.
        for &(verdict, _) in Verdict::ALL {
            let main = matches!(
                verdict,
                Verdict::Moved | Verdict::Policy | Verdict::Minor | Verdict::Unreadable
            );
            for path in ["", "x"] {
                let text = says(verdict, Basis::Rewrite, 2, path);
                assert!(main || text.contains("commit"), "{text}");
                assert!(main || !text.contains("changed since"), "{text}");
                assert!(main || text.contains("files are as you approved"), "{text}");
            }
        }
    }
}
