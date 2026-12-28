//! What a push changes, as it was pushed: also where the forge has no replay
//! of it whose PR page opens. It says what is in the way and what comes next.
use super::*;
use td_git::pack::Revision;

/// The index of an old push is kept under this name. A draft's branch never
/// has a result that waits to land, so nothing else is.
const PAST: &str = "refs/heads/draft/past-push";

/// Who an attempt to replay is by. Nothing it makes is kept.
const NOBODY: &[u8] = b"td-forge <td-forge@localhost> 0 +0000";

/// What became of a push that is no longer in the queue.
#[derive(Clone, Copy)]
enum Fate {
    Landed,
    /// The branch landed with a later push.
    Later,
    /// A later push took its place.
    Replaced,
    Deleted,
}

impl Fate {
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Landed => ("Landed", "This landed on main."),
            Self::Later => (
                "Replaced",
                "A later push took its place, and the branch landed with that.",
            ),
            Self::Replaced => ("Replaced", "A later push took its place."),
            Self::Deleted => (
                "Deleted",
                "The branch was deleted, and this push did not land.",
            ),
        }
    }
}

/// Why the PR of a push in the queue does not open, and what comes next.
fn words(state: &str) -> (&'static str, &'static str) {
    const PUSH: &str = "The next push opens it again.";
    match state {
        "draft" => (
            "A draft has no PR: the forge neither prepares nor checks it.",
            "Its author pushes it to a branch outside draft/ to have it reviewed.",
        ),
        "waits" => (
            "It goes on another PR, which the forge has not prepared.",
            "Once that one is prepared, the forge prepares this one on top of it.",
        ),
        "conflict" => (
            "It conflicts with main, so it cannot land as it is.",
            "It needs a push that is rebased on main, which the forge then prepares and checks by itself.",
        ),
        "clash" => (
            "It conflicts with the PR below it, so it cannot land on top of that.",
            "It needs a push that is rebased on that PR, which the forge then prepares and checks by itself.",
        ),
        "nonlinear" => (
            "Its history is not one line of commits from main, so the forge cannot replay it.",
            "It needs a push that is rebased on main, without merges.",
        ),
        "headers" => (
            "A commit has headers, such as a signature or an encoding, that a replay cannot keep.",
            "It needs a push without them, or one that is based on the current main.",
        ),
        "empty" => (
            "What it goes on has all of its commits already, so there is nothing to land.",
            "The branch can be deleted, or go on with another push.",
        ),
        "changes" => ("Changes were requested.", PUSH),
        "deferred" => ("It was deferred.", PUSH),
        "rejected" => ("It was rejected.", PUSH),
        "landed" => (
            "Its first commits landed. The forge has yet to prepare the rest.",
            "It does so by itself, and then the PR opens.",
        ),
        "stale" | "unprepared" => (
            "The forge has yet to prepare it on what it goes on now.",
            "It does so by itself, and then the PR opens.",
        ),
        _ => ("Its PR is open.", "Review it and decide there."),
    }
}

/// Where a push's own commits begin, if the store knows.
#[derive(Clone, Copy)]
enum Floor {
    None,
    /// The last commit of the PR below it.
    Below(stack::Name),
    /// The last of its commits that landed, with the PR of this name if it
    /// is known.
    Landed(Option<stack::Name>),
    /// What an old push was prepared from.
    Source,
    /// Main as it was before the push landed.
    Before,
}

/// A push and all that the page says of it from the store.
struct Push {
    objects: Objects,
    format: Format,
    name: String,
    nth: Option<u64>,
    /// Its newest candidate.
    ticket: Option<[u8; 32]>,
    /// Its state in the queue, or what became of it.
    state: Result<&'static str, Fate>,
    /// The candidate whose PR page opens.
    open: Option<[u8; 32]>,
    /// The PR below, and its push.
    below: Option<(stack::Name, u64)>,
    /// The branch's newest push, if that is another one.
    newer: Option<u64>,
    /// The owner approved the branch to land when ready.
    approved: bool,
    /// It is over, and only its first commits landed.
    part: bool,
    refused: Option<Refused>,
    /// The last commit shown, the snapshot that holds it and its branch.
    tip: Id,
    head: Head,
    reference: String,
    floor: (Option<Id>, Floor),
    /// Main, where the walk to the push's base may end on it.
    main: Option<Head>,
}

fn holds(
    admission: &impl Reservations,
    objects: &Objects,
    format: Format,
    (head, name): (&Head, &str),
    id: Id,
) -> Result<bool, Failure> {
    let mut buf = [0; 64];
    let tip = checked_tip(format, name, schedule::hex(&mut buf, head.id)?, head)?;
    objects.inspect(admission, head, tip, |reader| Ok(reader.contains(id)?))
}

impl Push {
    fn read(
        admission: &(impl Reservations + Sync),
        path: &Path,
        revision: u64,
        probe: bool,
    ) -> Result<Self, Failure> {
        let copy = |s: &str| {
            td_alloc::string_in(admission, s).map_err(|_| Failure::Refs(refs::Error::Allocation))
        };
        let before = revision.checked_sub(1).ok_or(Failure::Usage)?;
        // What an old push landed as: its result, and main before that.
        let mut landing = None;
        let mut part = false;
        let mut source = None;
        let mut now = None;
        let plain = queue::View::Plain;
        let (queue, (mut push, main)) = queue::with(admission, path, plain, |db, queue| {
            let (format, _) = current(db)?;
            let mut name = None;
            let args = [Arg::Value(Uint(before)), Arg::Value(Uint(revision))];
            db.query("history", &args, |r| {
                if name.is_none() {
                    name = Some(copy(text(&r, 1)?)?);
                }
                Ok(())
            })?;
            let name = name.ok_or(Failure::MissingCandidate)?;
            let at = Some(Historical::Submission(revision));
            let mut head =
                read_head(admission, db, format, &name, at)?.ok_or(Failure::MissingCandidate)?;
            let main =
                read_head(admission, db, format, MAIN, None)?.ok_or(Failure::MissingBranch)?;
            now = read_head(admission, db, format, &name, None)?;
            let mut ticket = None;
            let upto = Arg::Value(Uint(revision.saturating_add(1)));
            db.query("earlier_revision", &[Arg::Value(Text(&name)), upto], |r| {
                if number(&r, 1)? == revision {
                    ticket = Some(bytes::<32>(&r, 0)?);
                }
                Ok(())
            })?;
            let item = queue.items.iter().find(|i| i.revision == revision);
            let mut newer = None;
            let state = match item {
                Some(item) => Ok(status_of(item, None).1),
                None => {
                    if let Some(ticket) = &ticket {
                        let landed = read_status(db, ticket)?.1 == "landed";
                        db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
                            let id = |i| -> Result<Id, Failure> {
                                Ok(Id::from_hex(format, text(&r, i)?).ok_or_else(invalid)?)
                            };
                            source = Some(id(6)?);
                            // The rest of a push did not land with its prefix.
                            part = landed && id(2)? != id(1)?;
                            if landed && !part {
                                landing = Some((id(4)?, id(3)?));
                            }
                            Ok(())
                        })?;
                    }
                    let mut fate = Fate::Replaced;
                    db.query(
                        "branch_ended",
                        &[Arg::Value(Text(&name)), Arg::Value(Uint(revision))],
                        |r| {
                            let last = Id::from_hex(format, text(&r, 1)?) == Some(head.id);
                            fate = match (stack::flag(&r, 2)?, last) {
                                (true, true) => Fate::Landed,
                                (true, false) => Fate::Later,
                                (false, true) => Fate::Deleted,
                                (false, false) => Fate::Replaced,
                            };
                            Ok(())
                        },
                    )?;
                    if landing.is_some() {
                        fate = Fate::Landed;
                    }
                    let same = queue.items.iter().find(|i| i.name == name);
                    newer = same.map(|i| i.revision);
                    Err(fate)
                }
            };
            let stack = item.and_then(|i| i.stack.as_ref());
            let floor = match (stack, stack.and_then(|s| s.floor)) {
                (Some(stack), Some(id)) => match (stack.below(), stack.landed()) {
                    (Some(name), _) => (Some(id), Floor::Below(stack::named(name)?)),
                    (_, name) => (Some(id), Floor::Landed(name.map(stack::named).transpose()?)),
                },
                _ => (None, Floor::None),
            };
            let of = |name: &str| queue.items.iter().find(|i| i.name == name);
            let below = match item.and_then(|i| i.below()) {
                Some(name) => of(name).map(|i| (name, i.revision)),
                None => None,
            };
            let below = match below {
                Some((name, revision)) => Some((stack::named(name)?, revision)),
                None => None,
            };
            let mut approved = false;
            if item.is_some() {
                let consent = standing::of_branch(admission, db, &name)?;
                approved = consent.is_some_and(|c| !c.held);
            }
            // Its own snapshot is no branch's any more.
            head.unlanded = true;
            let push = Self {
                objects: Objects::open(path, &db.ready.store_id, false)?,
                format,
                nth: history::nth_push(db, &name, revision)?,
                name,
                ticket,
                state,
                open: item.and_then(opens).map(|p| p.ticket),
                below,
                newer,
                approved,
                part,
                refused: None,
                tip: head.id,
                head,
                reference: copy(PAST)?,
                floor,
                main: None,
            };
            Ok((push, main))
        })?;
        if let Some(item) = queue.items.iter().find(|i| i.revision == revision) {
            let now = now.ok_or(Failure::MissingBranch)?;
            if push.floor.0.is_none() && now.integrated.is_some() {
                push.floor = (now.integrated, Floor::Landed(None));
            }
            push.head = now;
            push.reference = copy(&push.name)?;
            push.main = Some(main);
            if probe && matches!(push.state, Ok("conflict" | "clash" | "headers")) {
                push.refused = refusal(admission, path, item)?;
            }
            return Ok(push);
        }
        let (objects, format) = (&push.objects, push.format);
        let has = |head: &Head, name: &str, id| holds(admission, objects, format, (head, name), id);
        if let Some((result, against)) = landing {
            // Main holds what landed, whatever became of the push.
            if has(&main, MAIN, result)? {
                push.tip = result;
                push.head = main;
                push.reference = copy(MAIN)?;
                push.floor = (Some(against), Floor::Before);
                return Ok(push);
            }
        }
        // What the branch or main has now has an index, the old push perhaps
        // none.
        let of_branch = match &now {
            Some(now) => has(now, &push.name, push.tip)?,
            None => false,
        };
        if let (Some(now), true) = (now, of_branch) {
            push.head = now;
            push.reference = copy(&push.name)?;
        } else if has(&main, MAIN, push.tip)? {
            push.head = main.copy_in(admission)?;
            push.reference = copy(MAIN)?;
        }
        match source {
            Some(source) => push.floor = (Some(source), Floor::Source),
            None => push.main = Some(main),
        }
        Ok(push)
    }
}

/// Ask the replay that the queue says fails what is in its way.
fn refusal(
    admission: &(impl Reservations + Sync),
    path: &Path,
    item: &queue::Item,
) -> Result<Option<Refused>, Failure> {
    let (Some(through), Some(against)) = (item.selection(), item.base.against()) else {
        return Ok(None);
    };
    let (mut a, mut b, mut c) = ([0; 64], [0; 64], [0; 64]);
    let request = Request {
        pin: Pin {
            name: &item.name,
            revision: item.revision,
            tip: schedule::hex(&mut a, item.tip)?,
        },
        against: schedule::hex(&mut b, against)?,
        below: item.base.below(),
        through: schedule::hex(&mut c, through)?,
        who: NOBODY,
        previous: item.sequence,
        floor: item.stack.as_ref().and_then(|s| s.floor),
    };
    match request.refused(admission, path) {
        // Something moved, or the replay takes more than a page may: the
        // changes are there to read all the same.
        Err(
            Failure::Refs(refs::Error::Stale)
            | Failure::StaleTip
            | Failure::MissingBranch
            | Failure::CandidateMismatch
            | Failure::Pack(Error::Limit | Error::Exceeds(_) | Error::NonLinear),
        ) => Ok(None),
        other => other,
    }
}

/// The one snapshot that holds both sides of a push's changes.
struct Closure<'r, 't, A>(&'r mut Reader<'t, A>);

impl<A: Reservations> Source for Closure<'_, '_, A> {
    fn blob(&mut self, id: Id, _: bool) -> Result<Vec<u8>, Failure> {
        Ok(self.0.read_blob(id)?)
    }
}

pub(in crate::repository::integrate::review) fn show<A: Reservations + Sync, W: Write>(
    page: &mut Page<'_, A>,
    path: &Path,
    query: &str,
    paired: bool,
    stream: &mut Stream<W>,
) -> Result<(), Failure> {
    let (number, view) = View::parse(query)?;
    let revision = revision_number(number)?;
    let whole = matches!(view, View::Pr);
    let push = Push::read(page.admission, path, revision, whole)?;
    // What was said of it follows the changes, without which it still stands.
    let mut said = Page {
        admission: page.admission,
        body: Vec::new(),
    };
    if whole {
        let talk = connect(|db| {
            db.snapshot(|db| {
                let from = opinion::remarks::At::push(revision);
                let topic = (push.format, push.name.as_str());
                talk::Talk::load(page.admission, db, topic, from, talk::Of::Push(paired))
            })
        })?;
        talk::section(&mut said, &push.objects, &talk, paired)?;
    }
    top(page, &push, Of::Push(revision), whole)?;
    let start = page.body.len();
    match draw(page, &push, Of::Push(revision), view, &said.body, stream) {
        Err(Failure::Pack(Error::Limit | Error::Exceeds(_)))
            if stream.state == Sending::Buffered =>
        {
            page.body.truncate(start);
            page.text("<p class=\"cut\">These changes need more than one page may read or hold. The pages of the push's commits and files hold less.</p>")?;
            Ok(page.add(&said.body)?)
        }
        other => other,
    }
}

/// The page down to why the PR does not open.
fn top(
    page: &mut Page<'_, impl Reservations>,
    push: &Push,
    of: Of,
    whole: bool,
) -> Result<(), Failure> {
    page.text(r#"<div class="row"><h1>"#)?;
    super::branch(page, &push.name)?;
    page.text("</h1>")?;
    match push.state {
        Ok(state) => badge(page, state, false, push.ticket.as_ref(), None)?,
        Err(fate) => page.markup(format_args!(
            r#"<span class="badge">{}</span>"#,
            fate.words().0
        ))?,
    }
    page.text(r#"</div><div class="tools"><span>"#)?;
    short(page, push.tip)?;
    if let Some(n) = push.nth {
        page.markup(format_args!(" &middot; {} push", history::Nth(n)))?;
    }
    page.text("</span>")?;
    if !whole {
        page.markup(format_args!(r#"<a href="?{of}">All changes</a>"#))?;
    }
    if let Some(key) = push.ticket.map(Id::Sha256) {
        page.markup(format_args!(
            r#"<a href="?history={key}">Decision history</a>"#
        ))?;
    }
    page.text("</div>")?;
    if !whole {
        return Ok(());
    }
    let (why, next) = match push.state {
        Ok(state) => words(state),
        Err(fate) if push.part => (fate.words().1, "Its first commits had landed before."),
        Err(fate) => (fate.words().1, ""),
    };
    page.markup(format_args!(
        r#"<p class="overview" id="why"><strong>{why}</strong> {next}"#
    ))?;
    if push.approved
        && matches!(
            push.state,
            Ok("conflict" | "clash" | "nonlinear" | "headers")
        )
    {
        page.text(" The approval stands, so it then lands when ready.")?;
    }
    if let Some((name, revision)) = &push.below {
        page.markup(format_args!(
            r#"<br>The PR below: <a href="?push={revision}">"#
        ))?;
        super::branch(page, name.as_str())?;
        page.text("</a>")?;
    }
    if let Some(newer) = push.newer {
        page.markup(format_args!(
            r#"<br><a href="?push={newer}">The newest push of this branch</a>"#
        ))?;
    }
    if let Some(key) = push.open.map(Id::Sha256) {
        page.markup(format_args!(r#"<br><a href="?pr={key}">Open the PR</a>"#))?;
    }
    Ok(page.text("</p>")?)
}

/// What the changes are compared with, in one line.
fn compared(page: &mut Page<'_, impl Reservations>, base: Option<Id>, with: Floor) -> Render {
    let Some(base) = base else {
        return page.text(r#"<p id="compared">It has no commit in common with main, so every file shows as added.</p>"#);
    };
    page.text(r#"<p id="compared">Compared with "#)?;
    short(page, base)?;
    match with {
        Floor::None => {
            page.text(", the newest commit that it shares with main. What main got since does not show here")?;
        }
        Floor::Below(name) => {
            page.text(", the last commit of the PR below it, ")?;
            super::branch(page, name.as_str())?;
        }
        Floor::Landed(name) => {
            page.text(", the last of its commits that are on main")?;
            if let Some(name) = name {
                page.text(", which came with ")?;
                super::branch(page, name.as_str())?;
            }
        }
        Floor::Source => page.text(", the commit that it was made on")?,
        Floor::Before => page.text(", which was main just before")?,
    }
    page.text(".</p>")
}

/// Which commit and file the replay stops at, and what main changed too.
fn conflict(
    page: &mut Page<'_, impl Reservations>,
    refused: &Refused,
    of: Of,
    series: &[Revision],
    listing: &Listing<'_>,
) -> Render {
    let file = |page: &mut Page<'_, _>, path: &[u8]| {
        let entry = listing.entries().find(|e| e.change.path == path);
        if let Some(entry) = entry {
            page.markup(format_args!("<a href=\"#f{}\">", entry.file))?;
        }
        page.text("<bdi>")?;
        page.review_text(path, false)?;
        page.text("</bdi>")?;
        match entry {
            Some(_) => page.text("</a>"),
            None => Ok(()),
        }
    };
    page.text(r#"<p id="conflict">"#)?;
    page.text(match refused.path {
        Some(_) => "The replay stops at ",
        None => "The headers are those of ",
    })?;
    match series.iter().position(|r| r.id == refused.commit) {
        Some(at) => page.markup(format_args!(
            r#"<a href="?{of}&amp;commit={}">commit {0}</a>"#,
            at + 1
        ))?,
        None => {
            page.text("commit ")?;
            short(page, refused.commit)?;
        }
    }
    let Some(path) = &refused.path else {
        return page.text(".</p>");
    };
    page.text(", with a conflict in ")?;
    file(page, path)?;
    page.text(".")?;
    let both = || refused.both.split(|b| *b == 0).filter(|p| !p.is_empty());
    let mut more = both().filter(|p| *p != path.as_slice()).count();
    if more > 0 {
        page.text(" Main changed these files of the push as well since: ")?;
        // The changes below are what the page is for.
        let room = page.body.len() + MOVED;
        for (at, path) in both().filter(|p| *p != path.as_slice()).enumerate() {
            if page.body.len() > room {
                page.markup(format_args!(" and {more} more"))?;
                break;
            }
            page.text(if at == 0 { "" } else { ", " })?;
            file(page, path)?;
            more -= 1;
        }
        page.text(".")?;
    }
    page.text("</p>")
}

// The list of files that main changed as well takes this much of a page.
const MOVED: usize = 64 << 10;

/// A commit's first parent and whether it is a merge.
fn parent(format: Format, revision: &Revision) -> Result<(Option<Id>, bool), Failure> {
    let commit = Commit::parse(format, &revision.body).ok_or_else(invalid)?;
    let mut parents = commit.parents();
    let first = parents.next();
    Ok((first, parents.next().is_some()))
}

fn draw<A: Reservations, W: Write>(
    page: &mut Page<'_, A>,
    push: &Push,
    of: Of,
    view: View,
    said: &[u8],
    stream: &mut Stream<W>,
) -> Result<(), Failure> {
    let (admission, format) = (page.admission, push.format);
    let (mut a, mut b) = ([0; 64], [0; 64]);
    let tip = schedule::hex(&mut a, push.head.id)?;
    let tip = checked_tip(format, &push.reference, tip, &push.head)?;
    push.objects.inspect(admission, &push.head, tip, |topic| {
        let mut series = Vec::new();
        let (floor, mut with) = push.floor;
        let mut base = match &push.main {
            None => topic.own(None, push.tip, floor, &mut series)?,
            Some(main) => {
                let onto = checked_tip(format, MAIN, schedule::hex(&mut b, main.id)?, main)?;
                push.objects.inspect(admission, main, onto, |main| {
                    Ok(topic.own(Some(main), push.tip, floor, &mut series)?)
                })?
            }
        };
        if base != floor {
            with = Floor::None;
        }
        // What it goes on has all of it: its last commit is still to see.
        let spent = series.is_empty();
        if spent {
            let last = topic.revision(push.tip)?;
            base = parent(format, &last)?.0;
            td_alloc::push_in(admission, &mut series, last).map_err(Error::from)?;
        }
        let revision = |step: usize| {
            let i = step.checked_sub(1).ok_or(Failure::Usage)?;
            series.get(i).ok_or(Failure::Usage)
        };
        // The two commits a view compares.
        let (step, from, to) = match view {
            View::Pr | View::File(FileChoice { step: 0, .. }, _) => (0, base, push.tip),
            View::Commit(step) | View::File(FileChoice { step, .. }, _) => {
                let commit = revision(step)?;
                (step, parent(format, commit)?.0, commit.id)
            }
        };
        let mut raw = Vec::new();
        topic.diff_between(from, to, &mut raw)?;
        let mut input = raw.as_slice();
        if let View::File(choice, view) = view {
            let (change, partner, next) = select(admission, format, &mut input, choice)?;
            file_links(page, of, choice, next)?;
            if step == 0 {
                page.text("<h2>All changes of the push</h2>")?;
            } else {
                heading(page, step, None, revision(step)?, true)?;
            }
            match partner {
                Some(other) => renamed(page, change, other)?,
                None => {
                    let file = choice.file;
                    let file = lines::File::In { of, step, file };
                    change.preview(page, format, &mut Closure(topic), (file, view))?;
                }
            }
            return Ok(file_links(page, of, choice, next)?);
        }
        let mut listing = Listing::read(admission, format, &mut input)?;
        if !input.is_empty() {
            return Err(invalid().into());
        }
        let budget = stat::PageBudget::starting_now();
        let mut counter = Counter::new(format, Closure(topic), budget);
        listing.measure(admission, &mut counter)?;
        let mut ending = Page {
            admission,
            body: Vec::new(),
        };
        if step == 0 {
            if let Some(refused) = &push.refused {
                conflict(page, refused, of, &series, &listing)?;
            }
            if spent {
                page.text(r#"<p id="compared">None of its commits is left. This is the last of them, compared with the one before it.</p>"#)?;
            } else {
                compared(page, base, with)?;
            }
            summary(page, &listing, &series, of)?;
            ending.add(said)?;
        } else {
            let commit = revision(step)?;
            commit_links(page, of, step, series.len())?;
            heading(page, step, None, commit, false)?;
            if parent(format, commit)?.1 {
                page.text("<p>This is a merge. These are its changes since its first parent.</p>")?;
            }
            commit_links(&mut ending, of, step, series.len())?;
        }
        page.text("<h2 id=\"files\">Files</h2>")?;
        let listed = diffstat(page, &listing)?;
        page.text("<h2 id=\"changes\">Changes</h2>")?;
        full(
            page,
            &listing,
            format,
            &mut counter.source,
            of,
            step,
            listed,
            &ending.body,
            stream,
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_state_whose_pr_does_not_open_has_words_of_its_own() {
        let states = [
            "draft",
            "waits",
            "conflict",
            "clash",
            "nonlinear",
            "headers",
            "empty",
            "changes",
            "deferred",
            "rejected",
            "landed",
            "stale",
            "unprepared",
        ];
        let open = words("pass");
        for state in states {
            let (why, next) = words(state);
            assert!(why != open.0 && !next.is_empty(), "{state}");
            assert!(why.ends_with('.') && next.ends_with('.'), "{state}");
        }
        for state in ["stacked", "fail", "approved", "running"] {
            assert_eq!(words(state), open);
        }
    }
}
