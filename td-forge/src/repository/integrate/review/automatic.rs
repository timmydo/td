//! Landing when ready: the owner's standing approval, what a candidate
//! changes beyond it, and the pause (DESIGN.md, "Standing approval").
use super::*;
use standing::{Beyond, Consent, Mark, Pause, Place, Waiting};

/// What keeps every approved branch from landing by itself.
pub(super) struct Switch<'a> {
    pub(super) pause: &'a Pause,
    pub(super) policy: standing::Policy,
    /// The site has pages for issues.
    pub(super) issues: bool,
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
    names: impl Iterator<Item = &'a str>,
) -> Render {
    let mut names = names.peekable();
    let mut before = "";
    while let Some(name) = names.next() {
        let last = names.peek().is_none();
        page.text(match before {
            "" => "",
            _ if last => " and ",
            between => between,
        })?;
        branch(page, name)?;
        before = ", ";
    }
    Ok(())
}

/// What the branch's group does. `lack` says why one that passed waits.
fn together(
    page: &mut Page<'_, impl Reservations>,
    group: &group::Together,
    lack: Option<standing::Lack>,
) -> Render {
    let (did, then) = match (group.check.state, &group.first) {
        ("pass", None) => ("Passed", "; landing"),
        (_, None) => ("Checking", ""),
        ("pass", _) => ("Failed once, passed when it ran again,", "; landing"),
        (_, Some(_)) => ("Failed once, checked again", ""),
    };
    page.markup(format_args!("{did} together with "))?;
    branch(page, &group.with)?;
    match group.more {
        0 => (),
        1 => page.text(" and 1 other")?,
        n => page.markup(format_args!(" and {n} others"))?,
    }
    page.text(lack.map_or(then, standing::Lack::says))
}

/// What landing a PR by hand costs the other approved ones.
#[derive(Default)]
pub(super) struct Cost {
    /// The group whose check starts over.
    pub(super) open: Option<group::Open>,
    /// How many others then need the full check on the new main.
    pub(super) need: u64,
}

impl Cost {
    pub(super) fn show(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        if let Some(open) = &self.open {
            let minutes = checks::timestamp_ms().saturating_sub(open.at_ms) / 60_000;
            page.markup(format_args!(
                r#"<p id="group">{} PRs have been checked together for {minutes} min. Landing this one starts that check over.</p>"#,
                open.size
            ))?;
        }
        match self.need {
            0 => Ok(()),
            1 => page.text(r#"<p id="after">Landing this one moves main: 1 other approved PR then needs the full check on the new main.</p>"#),
            n => page.markup(format_args!(
                r#"<p id="after">Landing this one moves main: {n} other approved PRs then need the full check on the new main.</p>"#
            )),
        }
    }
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
        page.text("On hold: it does not land and is checked last")?;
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
    } else if let (true, Some(group)) = (!mark.gate.holds(), &mark.group) {
        together(page, group, mark.lack)?;
    } else {
        let waits = mark.wanting(state);
        if waits.issue {
            issues::awaited(page, &mark.gate.awaits, switch.issues)?;
            return Ok(false);
        }
        page.markup(format_args!("{waits}"))?;
        return Ok(waits.review);
    }
    Ok(false)
}

/// One change of a standing approval. It names the PR, whose branch says
/// what stands if this approval has ended meanwhile.
pub(super) fn button(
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
    page.text(if mark.consent.by_policy() {
        "<br>Approved by the policy. "
    } else {
        "<br>"
    })?;
    words(page, mark, switch, state)
}

/// Whether the owner can approve an open PR from the queue: all of it is
/// prepared and not landed, and it is neither approved nor overridden for
/// them to land.
pub(in super::super) fn offered(item: &queue::Item) -> bool {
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

/// Why main's policy leaves an open PR to the owner.
pub(super) fn waiting(page: &mut Page<'_, impl Reservations>, asks: &Waiting) -> Render {
    page.text("Waits for your approval: ")?;
    page.text(asks.why())?;
    for (n, entry) in asks.kept().enumerate() {
        page.text(if n == 0 { "<code>" } else { ", <code>" })?;
        page.escape(entry.as_bytes(), false)?;
        page.text("</code>")?;
    }
    page.text(".")
}

fn approval(page: &mut Page<'_, impl Reservations>, consent: &Consent) -> Render {
    page.escape(standing::person(consent.actor.as_str()).as_bytes(), false)?;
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
    page.text("</strong>")?;
    let group = mark.group.as_ref();
    if let Some((group, first)) = group.and_then(|g| Some((g, g.first.as_ref()?))) {
        again::tell(page, first, group.check.state)?;
    }
    page.text("<p>Approved to land when ready by ")?;
    approval(page, &mark.consent)?;
    let policy = mark.consent.by_policy();
    page.text(if policy {
        ". That lasts until the PR lands, you end it, or a push touches what the policy keeps for you."
    } else {
        ". That lasts, whatever is pushed, until the PR lands, its branch is deleted or you end it."
    })?;
    if !mark.same && !policy {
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
            Self::No => Ok(()),
            Self::Off(policy) => {
                page.text(match why {
                    Why::Merged => "<p>Rebase the branch onto main to have the result checked. Automatic landing is off: ",
                    Why::Unpassed | Why::Reviews => "<p>Automatic landing is off: ",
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
            match standing::create(admission, path, &token, result, actor, |_| Ok(()))? {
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

// The list of commits stops once it is as long as this.
const LIST: usize = 1 << 19;

/// What the candidate holds beyond what the owner approved, file by file,
/// or with `&file=FILE` what of one file its view shows. Says whether it
/// shows a file.
pub(super) fn since<A: Reservations>(
    page: &mut Page<'_, A>,
    path: &Path,
    token: &[u8; 32],
    one: Option<(usize, lines::View)>,
) -> Result<bool, Failure> {
    let key = Id::Sha256(*token);
    let Some((topic, mark)) = standing::mark_of(page.admission, path, token)? else {
        return Err(refs::Error::Stale.into());
    };
    page.text(files::head(one.is_some()))?;
    branch(page, &topic)?;
    page.text("</h1></div>")?;
    if one.is_none() {
        page.markup(format_args!(
            r#"<div class="tools"><a href="?pr={key}">PR</a><a href="?history={key}">Decision history</a></div><h2>What changed since you approved</h2><p>Approved to land when ready by "#
        ))?;
        approval(page, &mark.consent)?;
        page.text(". This compares the PR with that change replayed onto the PR's main, so what main itself changed is left out. It holds nothing up.</p>")?;
    } else {
        page.markup(format_args!(
            r#"<p class="about"><a href="?pr={key}">PR</a> &middot; What changed since you approved</p>"#
        ))?;
    }
    let admission = page.admission;
    standing::beyond(admission, path, &mark.consent, token, |beyond| {
        let (deltas, fresh, contents) = match beyond {
            Beyond::Nothing => {
                page.text("<p>Nothing: these are the commits you approved.</p>")?;
                return Ok(false);
            }
            Beyond::Unknown => {
                page.markup(format_args!(
                    r#"<p>The forge kept no copy of what you approved, since main or the branch had already moved on when you did, or it was too large. <a href="?pr={key}">Review the whole PR</a>.</p>"#
                ))?;
                return Ok(false);
            }
            Beyond::Below => {
                page.markup(format_args!(
                    r#"<p>The PR below it has changed since you approved, so there is nothing to compare with. <a href="?pr={key}">Review the whole PR</a>.</p>"#
                ))?;
                return Ok(false);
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
                return Ok(false);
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
            let place = files::Place {
                file: lines::File::Since { key, file },
                at: file,
                of: deltas.len(),
                before: (i > 0).then_some(i),
                after: (file < deltas.len()).then_some(file + 1),
            };
            Change::between(delta.path, delta.expected, delta.actual).show(
                page,
                &place,
                view,
                || sides(delta, contents),
            )?;
            place.bar(page)?;
            return Ok(true);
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
            commits(page, fresh, key)?;
            return Ok(false);
        }
        order(page, key)?;
        page.text("<h3 id=\"files\">Files</h3>")?;
        let mut budget = stat::PageBudget::starting_now();
        let mut list = files::List::default();
        for (i, delta) in deltas.iter().enumerate() {
            let stat = size(admission, delta, contents, &mut budget)?;
            let change = Change::between(delta.path, delta.expected, delta.actual);
            let file = lines::File::Since { key, file: i + 1 };
            list.row(page, file, &change, None, stat)?;
        }
        list.end(page)?;
        commits(page, fresh, key)?;
        Ok(false)
    })
}

/// Both sides of a file, or nothing where the forge has one no more. What is
/// no blob holds nothing.
fn sides(
    delta: &standing::Delta<'_>,
    contents: &mut dyn standing::Contents,
) -> Result<Option<(Vec<u8>, Vec<u8>)>, Failure> {
    let mut read = |side: Side<'_>| match side.mode {
        "000000" | "160000" => Ok(Some(Vec::new())),
        _ => contents.read(side.id),
    };
    let Some(old) = read(delta.expected)? else {
        return Ok(None);
    };
    Ok(read(delta.actual)?.map(|new| (old, new)))
}

/// The lines of a file that changed, counted within the page's budget.
fn size(
    admission: &impl Reservations,
    delta: &standing::Delta<'_>,
    contents: &mut dyn standing::Contents,
    budget: &mut stat::PageBudget,
) -> Result<stat::Stat, Failure> {
    let module = |side: Side<'_>| matches!(side.mode, "000000" | "160000");
    if module(delta.expected) && module(delta.actual) {
        return Ok(stat::Stat::Submodule);
    }
    if delta.expected.id == delta.actual.id {
        return Ok(stat::Stat::Lines {
            added: 0,
            removed: 0,
        });
    }
    if !budget.open() {
        return Ok(stat::Stat::Uncounted);
    }
    match sides(delta, contents) {
        Ok(Some((old, new))) => {
            budget.charge(old.len().saturating_add(new.len()));
            Ok(lines::count(admission, &old, &new, budget)?)
        }
        Ok(None) => Ok(stat::Stat::Uncounted),
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => {
            budget.close();
            Ok(stat::Stat::Unread)
        }
        Err(other) => Err(other),
    }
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
    let room = page.body.len().saturating_add(LIST);
    page.text("<h3>Commits you have not approved</h3><ul class=\"files\">")?;
    for commit in fresh {
        if page.body.len() >= room {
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
            if page.body.len() >= room {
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
        page.escape(standing::person(text(&r, 0)?).as_bytes(), false)?;
        page.markup(format_args!(", {}. ", overrides::Utc(number(&r, 1)?)))?;
        let word = text(&r, 2)?;
        match standing::ended(word, bytes::<16>(&r, 5)? == epoch)? {
            None => page.text("Active.")?,
            Some(why) => {
                page.text(why)?;
                if word == "canceled" {
                    page.text(" by ")?;
                    page.escape(standing::person(text(&r, 3)?).as_bytes(), false)?;
                    page.markup(format_args!(", {}", overrides::Utc(number(&r, 4)?)))?;
                }
                page.text(".")?;
            }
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
        page.escape(standing::person(by.actor).as_bytes(), false)?;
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

/// The other branches a landed one was checked with, and that check: its state
/// and its first run, if it had two.
pub(super) fn checked(
    db: &mut Db<'_>,
    page: &mut Page<'_, impl Reservations>,
    ticket: &[u8; 32],
) -> Result<Option<(&'static str, Option<second::First>)>, Failure> {
    let Some((members, check, first)) = group::of_landing(page.admission, db, ticket)? else {
        return Ok(None);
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
    Ok(Some((check.state, first)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Holds no blob but "now", and tells which were asked for.
    struct Kept(Vec<String>);

    impl standing::Contents for Kept {
        fn read(&mut self, id: &str) -> Result<Option<Vec<u8>>, Failure> {
            self.0.push(id.to_owned());
            match id {
                "now" => Ok(Some(b"text\n".to_vec())),
                "large" => Err(Error::Limit.into()),
                _ => Ok(None),
            }
        }
    }

    #[test]
    fn a_file_whose_approved_side_is_gone_costs_the_others_nothing() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let side = |id| Side { mode: "100644", id };
        let mut budget = stat::PageBudget::starting_now();
        let mut kept = Kept(Vec::new());
        let mut stat = |expected, actual| {
            let delta = standing::Delta {
                path: b"a",
                expected,
                actual,
            };
            size(&admission, &delta, &mut kept, &mut budget)
                .ok()
                .unwrap()
        };
        assert_eq!(stat(side("gone"), side("large")), stat::Stat::Uncounted);
        let none = Side {
            mode: "000000",
            id: "none",
        };
        let one = stat::Stat::Lines {
            added: 1,
            removed: 0,
        };
        assert_eq!(stat(none, side("now")), one);
        assert_eq!(kept.0, ["gone", "now"]);
    }
}
