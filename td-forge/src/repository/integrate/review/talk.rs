//! What the owner and agents say of a PR, by time and beside its reviews, and
//! the form for the owner's part (DESIGN.md, "Comments on a PR").
use super::*;
use opinion::remarks::{self, At, By, Hold, Remark};
use opinion::{Gate, Review, Verdict};
use td_alloc::SmallText;

/// A comment's text whole, however much its escapes grow it: the texts of a
/// page have 64 KiB together, and a byte becomes at most 15.
const ROOM: usize = 1 << 20;
/// The longest form. A browser sends a line end as six bytes, any other
/// character as up to three for each of its bytes.
pub(super) const FORM_MAX: usize = 6 * opinion::MAX_TEXT + 1024;

/// One page of a PR's comments and the pushes it reaches, with their reviews.
pub(super) struct Talk {
    page: remarks::Page,
    /// Of each push whose newest comments are here, in that order.
    reviews: Vec<(u64, Vec<Review>)>,
    /// Which push of its branch the newest one here is.
    nth: Option<u64>,
    /// The page's own push takes comments: it is its branch's current one.
    open: bool,
    held: Option<Held>,
    /// The page's own push, and what its gate says.
    revision: u64,
    gate: Gate,
}

/// Who holds the page's own push.
struct Held {
    owner: bool,
    agent: Option<SmallText<64>>,
}

impl Held {
    fn load(db: &mut Db<'_>, revision: u64) -> Result<Option<Self>, Failure> {
        let held = Self {
            owner: remarks::held_by_owner(db, revision)?,
            agent: remarks::holder(db, revision, false)?,
        };
        Ok((held.owner || held.agent.is_some()).then_some(held))
    }

    fn show(&self, page: &mut Page<'_, impl Reservations>, revision: u64) -> Render {
        page.text(r#"<form method="post" action="/issue"><p>"#)?;
        page.text(match (self.owner, &self.agent) {
            (true, None) => "You hold",
            (true, Some(_)) => "You and the agent ",
            (false, _) => "The agent ",
        })?;
        if let Some(agent) = &self.agent {
            page.text("<strong>")?;
            page.escape(agent.as_str().as_bytes(), false)?;
            page.text(if self.owner {
                "</strong> hold"
            } else {
                "</strong> holds"
            })?;
        }
        page.markup(format_args!(r#" this PR until a push fixes it. No full check of it begins, and it does not land by itself.</p><button name="lift" value="{revision}">Lift the hold</button></form>"#))
    }
}

fn short(_: td_alloc::Error) -> Failure {
    refs::Error::Allocation.into()
}

/// Which page shows what was said.
pub(super) enum Of {
    /// An open PR's, which read these of its push before.
    Pr { nth: Option<u64>, gate: Gate },
    /// The history of a push.
    History,
    /// A push's, or one of what was said before; whether it has the form.
    Push(bool),
}

impl Talk {
    /// What was said of a PR up to `from`.
    pub(super) fn load(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        (format, topic): (Format, &str),
        from: At,
        of: Of,
    ) -> Result<Self, Failure> {
        let revision = from.revision;
        let page = remarks::page(admission, db, format, topic, from)?;
        let mut reviews = Vec::new();
        for push in page.pushes.iter().filter(|p| p.whole) {
            // Those of the page's own push are the caller's to show.
            if matches!(of, Of::Push(_)) || push.revision != revision {
                let list = opinion::read(admission, db, push.revision)?;
                td_alloc::push_in(admission, &mut reviews, (push.revision, list)).map_err(short)?;
            }
        }
        let mut talk = Self {
            nth: None,
            open: false,
            held: None,
            revision,
            gate: Gate::default(),
            page,
            reviews,
        };
        match of {
            Of::Pr { nth, gate } => {
                (talk.nth, talk.open, talk.gate) = (nth, true, gate);
                if gate.held.is_some() {
                    talk.held = Held::load(db, revision)?;
                }
            }
            // No more is read than what is shown needs.
            Of::History | Of::Push(false) if talk.silent() => {}
            Of::History | Of::Push(_) => {
                talk.nth = history::nth_push(db, topic, revision)?;
                talk.open = remarks::is_open(db, topic, revision)?;
                if talk.open {
                    talk.held = Held::load(db, revision)?;
                    let own = talk.page.pushes.iter().find(|p| p.revision == revision);
                    if let Some(own) = own.filter(|_| talk.accepts()) {
                        let gate = opinion::wanted::standing(db, topic, revision, own.tip)?.0;
                        talk.gate = gate.unwrap_or_default();
                    }
                }
            }
        }
        Ok(talk)
    }

    /// Whether the owner said here that they accept the page's own push.
    fn accepts(&self) -> bool {
        let mut said = self.page.remarks.iter();
        said.any(|r| r.at.revision == self.revision && r.accepts())
    }

    fn silent(&self) -> bool {
        self.page.remarks.is_empty() && self.reviews.iter().all(|(_, list)| list.is_empty())
    }

    /// Which push of its branch `revision` was.
    fn which(&self, page: &mut Page<'_, impl Reservations>, revision: u64) -> Render {
        let at = self.page.pushes.iter().position(|p| p.revision == revision);
        let nth = self
            .nth
            .zip(at)
            .and_then(|(n, at)| n.checked_sub(at as u64));
        match nth {
            Some(n) => page.markup(format_args!(" &middot; {} push", history::Nth(n))),
            None => Ok(()),
        }
    }
}

/// Something said, by its push and time.
enum Entry<'a> {
    Said(&'a Remark),
    /// A review of the page's own push, shown whole.
    Own(&'a Review),
    /// Another, which its push's history shows.
    Review(u64, &'a Review),
}

impl Entry<'_> {
    /// Comments of one moment stand as they were written.
    fn when(&self, own: u64) -> (u64, u64, u64) {
        match self {
            Self::Said(r) => (r.at.revision, r.at_ms, r.at.ordinal),
            Self::Own(r) => (own, r.at_ms, 0),
            Self::Review(revision, r) => (*revision, r.at_ms, 0),
        }
    }
}

fn remark(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    talk: &Talk,
    said: &Remark,
    room: &mut usize,
) -> Render {
    page.text("<article><strong>")?;
    page.escape(said.author.as_str().as_bytes(), false)?;
    page.markup(format_args!(
        "</strong><span>{} &middot; {}",
        said.by(),
        overrides::Utc(said.at_ms)
    ))?;
    talk.which(page, said.at.revision)?;
    page.text(match said.hold {
        Hold::None => "",
        Hold::Held if talk.open && said.at.revision == talk.revision => {
            " &middot; <strong>Held until fixed</strong>"
        }
        Hold::Held => " &middot; Held that push",
        Hold::Lifted => " &middot; Hold lifted",
        Hold::SaysAccepted if said.counts(talk.revision, talk.gate) => {
            " &middot; <strong>Accepted despite the review</strong>"
        }
        Hold::SaysAccepted => " &middot; Accepted that push despite the review, as it was then",
        Hold::TakenBack => " &middot; Accepted despite the review, then taken back",
    })?;
    page.text("</span></article>")?;
    let Ok(text) = said.load(page.admission, objects) else {
        return page.text("<p>Its text cannot be read.</p>");
    };
    opinions::words(page, &text, room)
}

/// What a form names that accepts a push: that, how many reviews of it the
/// page has, and the candidate shown.
struct Accept {
    revision: u64,
    reviews: usize,
    /// What it lacks is a review by another model family.
    lacking: bool,
    ticket: [u8; 32],
}

impl std::fmt::Display for Accept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ticket = Id::Sha256(self.ticket);
        let lacking = if self.lacking { ".lacking" } else { "" };
        write!(f, "{}.{}.{ticket}{lacking}", self.revision, self.reviews)
    }
}

impl Accept {
    fn parse(value: &str) -> Result<Self, Failure> {
        let (value, lacking) = match value.strip_suffix(".lacking") {
            Some(value) => (value, true),
            None => (value, false),
        };
        let mut parts = value.splitn(3, '.');
        let mut next = || parts.next().ok_or(Failure::Usage);
        Ok(Self {
            revision: revision_number(next()?)?,
            reviews: usize::try_from(previous_number(next()?)?).map_err(|_| Failure::Usage)?,
            lacking,
            ticket: checks::digest(next()?)?,
        })
    }

    fn form(&self, page: &mut Page<'_, impl Reservations>, text: &str) -> Render {
        let skips = if self.lacking {
            "the missing review"
        } else {
            "this review's fix"
        };
        page.markup(format_args!(r#"<form method="post" action="/issue" class="comment" id="accept"><input type="hidden" name="accept" value="{self}"><p>Good enough as it is? Accepted, this push gets its full check in its turn and lands once that passes and you have approved it: only {skips} is skipped, not a hold, a PR below, an issue it waits for or a conflict.</p><label>Reason<textarea name="text" rows="2" required maxlength="{}">
"#, opinion::MAX_TEXT))?;
        page.escape(text.as_bytes(), true)?;
        page.text("</textarea></label><button>")?;
        page.text(if self.lacking {
            "Accept without that review"
        } else {
            "Accept despite the review"
        })?;
        page.text("</button></form>")
    }
}

/// That the owner accepted the page's own push, and the way back.
fn accepted(page: &mut Page<'_, impl Reservations>, revision: u64) -> Render {
    page.markup(format_args!(r#"<form method="post" action="/issue" id="accept"><p><strong>You accepted this push despite its review.</strong> It lands once its full check passes and it is approved. Its agent need not push for the findings: a push ends this and is reviewed as always.</p><button name="unaccept" value="{revision}">Take it back</button></form>"#))
}

/// The entries by time, then what the owner can add. `own` are the reviews
/// of the page's own push, the one that leads the page among them, and
/// `accept` is its candidate, if that is all of the push.
pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    talk: &Talk,
    (own, leads): (&[Review], Option<&Review>),
    accept: Option<(&[u8; 32], Gate)>,
    paired: bool,
) -> Render {
    let mut accept = accept.filter(|_| talk.open && paired);
    let waits = |r: &&Review| r.latest && r.verdict == Verdict::Wait;
    let asks = own.iter().filter(waits).max_by_key(|r| r.at_ms);
    let mut entries: Vec<Entry<'_>> = Vec::new();
    let latest = own.iter().filter(|r| r.latest).map(Entry::Own);
    let before = own.iter().filter(|r| !r.latest);
    let before = before.map(|r| Entry::Review(talk.revision, r));
    let others = talk.reviews.iter();
    let others = others.flat_map(|(n, list)| list.iter().map(|r| Entry::Review(*n, r)));
    let said = talk.page.remarks.iter().map(Entry::Said);
    for entry in latest.chain(before).chain(others).chain(said) {
        td_alloc::push_in(page.admission, &mut entries, entry)?;
    }
    entries.sort_unstable_by_key(|e| e.when(talk.revision));
    page.text(r#"<div id="said">"#)?;
    if let Some(older) = talk.page.older {
        page.markup(format_args!(
            r#"<p><a href="?said={older}">Earlier comments and reviews</a></p>"#
        ))?;
    }
    let (mut reviews, mut remarks) = (opinions::PR_ROOM, ROOM);
    for entry in &entries {
        match entry {
            Entry::Said(said) => remark(page, objects, talk, said, &mut remarks)?,
            Entry::Own(review) => {
                let leads = leads.is_some_and(|r| std::ptr::eq(r, *review));
                opinions::entry(page, objects, review, leads, &mut reviews)?;
                // Beside the findings, the last ones if there are several.
                if !asks.is_some_and(|r| std::ptr::eq(r, *review)) {
                    continue;
                }
                match accept.take() {
                    Some((_, gate)) if gate.accepted => accepted(page, talk.revision)?,
                    Some((ticket, gate)) if gate.wait => Accept {
                        revision: talk.revision,
                        reviews: own.len(),
                        lacking: false,
                        ticket: *ticket,
                    }
                    .form(page, "")?,
                    _ => {}
                }
            }
            Entry::Review(revision, review) => {
                opinions::brief(page, review)?;
                talk.which(page, *revision)?;
                page.markup(format_args!(
                    r#" &middot; <a href="?history={}">Read it</a></span></article>"#,
                    Id::Sha256(review.ticket)
                ))?;
            }
        }
    }
    page.text("</div>")?;
    if let Some((ticket, _)) = accept.filter(|(_, gate)| !gate.wait && gate.can_be_accepted()) {
        let lacking = Accept {
            revision: talk.revision,
            reviews: own.len(),
            lacking: true,
            ticket: *ticket,
        };
        lacking.form(page, "")?;
    }
    if accept.is_some_and(|(_, gate)| gate.accepted) {
        accepted(page, talk.revision)?;
    }
    if talk.open && paired {
        if let Some(held) = &talk.held {
            held.show(page, talk.revision)?;
        }
        form(page, talk.revision, "", false)?;
    }
    Ok(())
}

fn form(page: &mut Page<'_, impl Reservations>, revision: u64, text: &str, hold: bool) -> Render {
    page.markup(format_args!(r#"<form method="post" action="/issue" class="comment" id="say"><input type="hidden" name="say" value="{revision}"><label>Comment for the PR's agent<textarea name="text" rows="4" required maxlength="{}">
"#, opinion::MAX_TEXT))?;
    page.escape(text.as_bytes(), true)?;
    let checked = if hold { " checked" } else { "" };
    page.markup(format_args!(r#"</textarea></label><label class="tick"><input type="checkbox" name="hold" value="on"{checked}> Hold until fixed</label><button>Comment</button></form>"#))
}

/// The heading and what was said, for a page that is not an open PR's.
pub(super) fn section(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    talk: &Talk,
    paired: bool,
) -> Render {
    if talk.silent() && !(talk.open && paired) {
        return Ok(());
    }
    page.text("<h2>Comments and reviews</h2>")?;
    show(page, objects, talk, (&[], None), None, paired)
}

/// The branch that a push is of.
fn topic(admission: &impl Reservations, db: &mut Db<'_>, revision: u64) -> Result<String, Failure> {
    let before = revision.checked_sub(1).ok_or(Failure::Usage)?;
    let args = [Arg::Value(Uint(before)), Arg::Value(Uint(revision))];
    let mut name = None;
    db.query("history", &args, |r| {
        if name.is_none() {
            name = Some(td_alloc::string_in(admission, text(&r, 1)?).map_err(short)?);
        }
        Ok(())
    })?;
    let name = name.ok_or(Failure::MissingCandidate)?;
    // Others moved the branch as well: its end, or a publication.
    let mut pushed = false;
    let args = [Arg::Value(Uint(revision)), Arg::Value(Text(&name))];
    db.query("submission", &args, |_| {
        pushed = true;
        Ok(())
    })?;
    if !pushed || !submittable(&name) {
        return Err(Failure::MissingCandidate);
    }
    Ok(name)
}

/// `?said=PLACE`: what was said before the page that links here.
pub(super) fn earlier(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    query: &str,
) -> Result<(), Failure> {
    let from = At::parse(query)?;
    let (objects, name, talk) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let name = topic(page.admission, db, from.revision)?;
            let (format, _) = current(db)?;
            let mut talk = Talk::load(page.admission, db, (format, &name), from, Of::Push(false))?;
            // The newest page is where to answer.
            talk.open = false;
            Ok((objects, name, talk))
        })
    })?;
    page.text(r#"<div class="row"><h1>"#)?;
    branch(page, &name)?;
    page.markup(format_args!(
        r#"</h1></div><div class="tools"><a href="?push={}">This push</a></div>"#,
        from.revision
    ))?;
    Ok(section(page, &objects, &talk, false)?)
}

/// Where to go once something was said of a push: the open PR, or else the
/// push.
fn place(db: &mut Db<'_>, topic: &str, revision: u64) -> Result<After, Failure> {
    let ticket = opinion::prepared(db, topic)?;
    Ok(match ticket {
        Some(ticket) => After::Said(Id::Sha256(ticket)),
        None => After::SaidOf(revision),
    })
}

/// The push that a form was for is not the open one any more.
const PASSED: &str = "409 Conflict";

/// A form that was refused or failed, as it was sent.
struct Sent<'a> {
    /// Unknown if the store did not say.
    topic: Option<&'a str>,
    /// The push that it was written for.
    revision: u64,
    /// The branch's push now, if it takes comments.
    now: Option<u64>,
    /// The writer is told of a newer push, so the form is for that one.
    told: bool,
    text: &'a str,
    hold: bool,
    /// It was to accept the push. That needs a look at the PR's findings, so
    /// its form is not here for another state than was shown.
    accept: Option<&'a Accept>,
}

fn again(
    page: &mut Page<'_, impl Reservations>,
    actor: &str,
    why: &str,
    sent: &Sent<'_>,
) -> Result<(), Failure> {
    issues::outside(page, actor)?;
    page.text(r#"<div class="row"><h1>"#)?;
    match sent.topic {
        Some(topic) => branch(page, topic)?,
        None => page.text("Comment")?,
    }
    page.markup(format_args!(
        r#"</h1></div><p class="overview" role="alert"><strong>{why}</strong>"#
    ))?;
    if let Some(now) = sent.now {
        let which = if now != sent.revision || sent.accept.is_some() {
            "newest "
        } else {
            ""
        };
        page.markup(format_args!(
            r#" <a href="/?push={now}">Look at the {which}push</a>"#
        ))?;
    }
    page.text("</p>")?;
    match sent.now {
        Some(_) if sent.accept.is_some() && !sent.told => {
            if let Some(accept) = sent.accept {
                accept.form(page, sent.text)?;
            }
        }
        Some(now) if sent.accept.is_none() => {
            let to = if sent.told { now } else { sent.revision };
            form(page, to, sent.text, sent.hold)?;
        }
        _ => opinions::words(page, sent.text.as_bytes(), &mut { ROOM })?,
    }
    Ok(page.text("</main></body></html>")?)
}

/// Whether a form of `/issue` is one of this page's.
pub(super) fn takes(body: &str) -> bool {
    ["say=", "lift=", "accept=", "unaccept="]
        .iter()
        .any(|field| body.starts_with(field))
}

/// Where to go once the form is done. A failure to find the PR must not say
/// that nothing was saved.
fn saved(topic: &str, revision: u64) -> After {
    connect(|db| place(db, topic, revision)).unwrap_or(After::SaidOf(revision))
}

fn apply(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    actor: &str,
    body: &str,
) -> Result<Result<After, &'static str>, Failure> {
    let started = std::time::Instant::now();
    let admission = page.admission;
    if let Some(value) = body.strip_prefix("lift=") {
        let revision = revision_number(value)?;
        let name = connect(|db| topic(admission, db, revision))?;
        remarks::lift(admission, path, By::Owner(actor), &name, Some(revision))?;
        return Ok(Ok(saved(&name, revision)));
    }
    if let Some(value) = body.strip_prefix("unaccept=") {
        let revision = revision_number(value)?;
        let name = connect(|db| topic(admission, db, revision))?;
        opinion::accept::take_back(path, actor, &name, Some(revision))?;
        return Ok(Ok(saved(&name, revision)));
    }
    let (value, accepts) = match body.strip_prefix("accept=") {
        Some(value) => (value, true),
        None => (body.strip_prefix("say=").ok_or(Failure::Usage)?, false),
    };
    let (push, rest) = value.split_once("&text=").ok_or(Failure::Usage)?;
    let (raw, hold) = match rest.split_once("&hold=").filter(|_| !accepts) {
        Some((raw, "on")) => (raw, true),
        Some(_) => return Err(Failure::Usage),
        None => (rest, false),
    };
    let accept = accepts.then(|| Accept::parse(push)).transpose()?;
    let revision = match &accept {
        Some(accept) => accept.revision,
        None => revision_number(push)?,
    };
    let mut buf = td_alloc::filled_vec(admission, raw.len(), 0u8).map_err(short)?;
    let len = feedback::decode(raw, &mut buf)?.len();
    let typed = buf.get_mut(..len).ok_or_else(invalid)?;
    let len = crate::repository::issues::unix_lines(typed);
    let typed = buf.get(..len).ok_or_else(invalid)?;
    let text = std::str::from_utf8(typed).map_err(|_| Failure::Usage)?;
    // The form as it was, with what was typed. It needs nothing of the store.
    // One that was `refused` before the failure was certainly not saved.
    type Why = (&'static str, &'static str);
    let kept = |page: &mut Page<'_, _>, topic: Option<&str>, failure, refused: Option<Why>| {
        if matches!(failure, Failure::Usage | Failure::MissingCandidate) {
            return Err(failure);
        }
        log(Some("comment form"), started, &failure);
        let answer = refused.or_else(|| for_now(&failure, true));
        let (status, why) = answer.unwrap_or((
            "500 Internal Server Error",
            "It is not certain that this was saved. Look at the push before you send it again.",
        ));
        let sent = Sent {
            topic,
            revision,
            now: Some(revision),
            // Such an acceptance is not offered again.
            told: status == PASSED,
            text,
            hold,
            accept: accept.as_ref(),
        };
        again(page, actor, why, &sent)?;
        Ok(Err(status))
    };
    let name = match connect(|db| topic(admission, db, revision)) {
        Ok(name) => name,
        Err(e) => return kept(page, None, e, None),
    };
    let (mut why, status) = match opinion::said(admission, typed) {
        Ok(said) if said.is_empty() => (
            if accepts {
                "Not saved: it needs a reason."
            } else {
                "Not saved: a comment needs a text."
            },
            "422 Unprocessable Content",
        ),
        Err(Failure::Refs(refs::Error::Limit)) => (
            "Not saved: a comment holds at most 64 KiB of text.",
            "422 Unprocessable Content",
        ),
        Err(e) => return kept(page, Some(&name), e, None),
        Ok(said) if accept.is_some() => {
            let shown = accept.as_ref().map(|a| (a.reviews, a.ticket));
            let seen = opinion::accept::Seen {
                revision,
                page: shown,
            };
            match opinion::accept::accept(admission, path, actor, (&name, seen), &said) {
                Ok(()) => return Ok(Ok(saved(&name, revision))),
                Err(Failure::Refs(refs::Error::Stale) | Failure::Review(_)) => (
                    "Not saved: the push, its commits or its reviews changed since you read them. Look at the PR again.",
                    PASSED,
                ),
                Err(e) => return kept(page, Some(&name), e, None),
            }
        }
        Ok(said) => {
            let by = By::Owner(actor);
            match remarks::post(admission, path, by, (&name, Some(revision)), hold, &said) {
                Ok((at, _)) => return Ok(Ok(saved(&name, at.revision))),
                Err(Failure::Refs(refs::Error::Stale)) => (
                    "Not saved: the branch was pushed again while you wrote. Read the new push, then send this again if it still holds.",
                    PASSED,
                ),
                Err(Failure::Review(_)) => (
                    "Not saved: the PR is over: it landed, or its branch was deleted.",
                    PASSED,
                ),
                Err(e) => return kept(page, Some(&name), e, None),
            }
        }
    };
    let read = connect(|db| {
        db.snapshot(|db| {
            let now = remarks::newest_open(db, &name)?;
            let began = match now {
                Some(now) => remarks::began(db, &name, now)?,
                None => 0,
            };
            Ok((now, began > revision))
        })
    });
    let (now, other) = match read {
        Ok(read) => read,
        Err(e) => return kept(page, Some(&name), e, Some((status, why))),
    };
    let told = status == PASSED;
    if other && told && !accepts {
        why = "Not saved: the PR you wrote for is over, and its branch has a new one. Read that, then send this again if it belongs there.";
    }
    let sent = Sent {
        topic: Some(&name),
        revision,
        now,
        told,
        text,
        hold,
        accept: accept.as_ref(),
    };
    again(page, actor, why, &sent)?;
    Ok(Err(status))
}

/// Answer the form of a comment, or of the end of a hold.
pub(super) fn submit(out: impl Write, path: &Path, actor: &str, body: &str) -> Result<(), Failure> {
    let started = std::time::Instant::now();
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut page = Page {
        admission: &admission,
        body: Vec::new(),
    };
    match apply(&mut page, path, actor, body) {
        Ok(Ok(to)) => redirect(out, to),
        Ok(Err(status)) => respond(out, status, &page.body),
        Err(Failure::Usage) => respond(out, "400 Bad Request", b"Invalid review request."),
        Err(Failure::MissingCandidate) => respond(out, "404 Not Found", b"No such push."),
        // The end of a hold or of an acceptance: that push has none now.
        Err(Failure::Review(_) | Failure::Refs(refs::Error::Stale)) => respond(
            out,
            "409 Conflict",
            if body.starts_with("lift=") {
                &b"That hold has ended already. <a href=\"/?\">Queue</a>"[..]
            } else {
                &b"That push is not accepted any more. <a href=\"/?\">Queue</a>"[..]
            },
        ),
        Err(failure) => {
            log(Some("comment form"), started, &failure);
            let other = "It is not certain that this was done. <a href=\"/?\">Look at the PR</a> before you send it again.";
            failed(out, &failure, true, other)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_of_one_moment_stand_as_they_were_written() {
        let said = [(4, 7, 3), (4, 7, 2), (4, 7, 1), (3, 9, 1)];
        let said = said.map(|(push, at, n)| Remark::of(push, at, n));
        let mut entries = said.each_ref().map(Entry::Said);
        entries.sort_unstable_by_key(|e| e.when(4));
        let order = entries.map(|e| e.when(4));
        assert_eq!(order, [(3, 9, 1), (4, 7, 1), (4, 7, 2), (4, 7, 3)]);
    }
}
