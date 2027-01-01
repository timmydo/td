//! What landed on main, the newest first (DESIGN.md, "What landed").
use super::*;
use opinion::{Gate, Review};
pub(super) mod findings;
pub(super) mod forward;

/// The landings of one page.
const PAGE: usize = 16;
/// The store lists 32 landings from a generation on. A page looks back in
/// steps of as many generations, so that one query has all of a step, at most
/// `STEPS` of them, and a link goes on.
const STEP: u64 = 32;
const STEPS: usize = 32;
/// The commits of one landing that are listed below its first.
const COMMITS: usize = 20;
/// What reviews may take of a page, escaped: their parts for the owner, and
/// their findings.
const PARTS: usize = 768 << 10;
const FINDINGS: usize = 768 << 10;

/// Whose decision a landing was.
#[derive(Clone, Copy, PartialEq, Eq)]
enum By {
    Policy,
    Owner,
    Hand { unchecked: bool },
}

/// One landing, from the store.
struct Landing {
    generation: u64,
    ticket: [u8; 32],
    topic: String,
    revision: u64,
    /// It took the whole push, not its first commits only.
    whole: bool,
    /// Main before and after it.
    from: Id,
    to: Id,
    /// Its last commit as pushed, and the one before its first.
    read: [Id; 2],
    /// How it stood to agents' reviews.
    stood: &'static str,
    by: By,
    at_ms: u64,
    /// `at_ms` is when it landed, not only a time before that.
    exact: bool,
    /// The other branches that its check was for.
    with: Vec<String>,
    reviews: Vec<Review>,
}

/// The generation that the first page goes on before.
fn end(db: &mut Db<'_>) -> Result<u64, Failure> {
    let mut last = 0;
    db.query("last_landing", &[], |r| {
        last = number(&r, 0)?;
        Ok(())
    })?;
    Ok(last.saturating_add(1))
}

/// The newest landings before a generation, and the generation that a next
/// page goes on before. Below those of the page is one more, if there is one, for
/// its time. What a page asks for does not grow with their number.
fn rows(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    mut before: u64,
) -> Result<(Vec<Landing>, Option<u64>), Failure> {
    let mut list = Vec::new();
    for _ in 0..STEPS {
        // The first generation is 1.
        if before <= 1 || list.len() > PAGE {
            break;
        }
        let after = before.saturating_sub(STEP + 1);
        let at = list.len();
        db.query("landed_after", &[Arg::Value(Uint(after))], |r| {
            if number(&r, 0)? < before {
                let landing = Landing::of(admission, format, &r)?;
                td_alloc::push_in(admission, &mut list, landing)
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok(())
        })?;
        list.get_mut(at..).ok_or_else(invalid)?.reverse();
        before = after.saturating_add(1);
    }
    let next = if list.len() > PAGE {
        list.truncate(PAGE + 1);
        list.get(PAGE - 1).map(|l| l.generation)
    } else {
        Some(before).filter(|g| *g > 1)
    };
    Ok((list, next))
}

impl Landing {
    /// A row of `landed_after`.
    fn of(admission: &impl Reservations, format: Format, r: &Row<'_>) -> Result<Self, Failure> {
        let id = |i| opinion::id(format, r, i);
        Ok(Self {
            generation: number(r, 0)?,
            ticket: bytes(r, 1)?,
            topic: td_alloc::string_in(admission, text(r, 2)?)
                .map_err(|_| refs::Error::Allocation)?,
            revision: number(r, 3)?,
            whole: id(4)? == id(6)?,
            from: id(7)?,
            to: id(8)?,
            read: [id(6)?, id(5)?],
            stood: match (text(r, 16)?, text(r, 15)?) {
                ("unfiled", _) => {
                    ", and you accepted it despite its review, whose findings are not filed as an issue"
                }
                ("open" | "filed", _) => ", and you accepted it despite its review",
                (_, "passed") => "",
                (_, "none") => ", without a review",
                (_, "wait") => ", though a review, an agent or you asked for a fix",
                _ => ", before the forge knew reviews",
            },
            by: By::Hand { unchecked: false },
            at_ms: 0,
            exact: false,
            with: Vec::new(),
            reviews: Vec::new(),
        })
    }

    /// Who decided on it and when.
    fn when(&mut self, db: &mut Db<'_>) -> Result<(), Failure> {
        let mut by = None;
        standing::landed(db, &self.ticket, |landed| {
            let who = match landed.actor {
                standing::BY_POLICY => By::Policy,
                _ => By::Owner,
            };
            by = Some((who, landed.landed_ms));
            Ok(())
        })?;
        if let Some((by, at_ms)) = by {
            (self.by, self.at_ms, self.exact) = (by, at_ms, true);
            return Ok(());
        }
        // The forge keeps no time of a landing by hand, only of what was
        // before it.
        let mut waived = false;
        overrides::read(db, &self.ticket, |_, _, _, at_ms| {
            waived = true;
            self.at_ms = at_ms;
            Ok(())
        })?;
        self.by = By::Hand { unchecked: waived };
        if !waived {
            self.at_ms = self.prepared(db)?;
        }
        Ok(())
    }

    /// When the candidate that landed was prepared.
    fn prepared(&self, db: &mut Db<'_>) -> Result<u64, Failure> {
        let mut at_ms = None;
        let args = [
            Arg::Value(Text(&self.topic)),
            Arg::Value(Uint(self.revision.saturating_add(1))),
        ];
        db.query("earlier_revision", &args, |r| {
            if bytes::<32>(&r, 0)? == self.ticket {
                at_ms = Some(number(&r, 4)?);
            }
            Ok(())
        })?;
        if let Some(at_ms) = at_ms {
            return Ok(at_ms);
        }
        // Another came after it: the rest of a push of which it took a part.
        let mut sequence = 0;
        db.query("ticket_position", &[Arg::Value(Bytes(&self.ticket))], |r| {
            sequence = number(&r, 2)?;
            Ok(())
        })?;
        let mut at_ms = 0;
        let args = [Arg::Value(Uint(self.revision)), Arg::Value(Uint(sequence))];
        db.query("queued", &args, |r| {
            at_ms = number(&r, 6)?;
            Ok(())
        })?;
        Ok(at_ms)
    }

    /// What it was checked with, and its reviews.
    fn fill(
        &mut self,
        admission: &impl Reservations,
        db: &mut Db<'_>,
        format: Format,
    ) -> Result<(), Failure> {
        if self.exact {
            self.with = group::landed_with(admission, db, &self.ticket, self.revision)?;
        }
        self.reviews = opinion::read(admission, db, self.revision)?;
        opinion::trace(db, format, &mut self.reviews, &self.ticket, ANY)
    }

    /// The review that covered what landed.
    fn review(&self) -> Option<&Review> {
        opinion::leading(&self.reviews, &self.ticket, self.read, ANY)
    }
}

/// Each reviewer's latest review is looked at, whatever it says.
const ANY: Gate = Gate {
    wait: false,
    held: None,
    allowed: true,
    covered: true,
    cross: None,
    accepted: false,
    awaits: awaited::Awaited::NONE,
};

/// A landing by hand came after what is known to be before it. The one below
/// the page is dropped once its time is used.
fn date(list: &mut Vec<Landing>) {
    let mut last = 0;
    for landing in list.iter_mut().rev() {
        if !landing.exact {
            landing.at_ms = landing.at_ms.max(last);
        }
        last = landing.at_ms;
    }
    list.truncate(PAGE);
}

/// How far the owner has seen what landed, and since when. It is a note
/// beside the store, one for all their devices, and decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    upto: u64,
    at_ms: u64,
}

impl Seen {
    /// Of another epoch the same generation is another landing.
    fn key(db: &Db<'_>) -> [u8; 32] {
        let mut key = [0; 32];
        for (to, from) in key.iter_mut().zip(db.ready.store_epoch) {
            *to = from;
        }
        key
    }

    /// One that is damaged says nothing.
    fn parse(text: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
        let (upto, at_ms) = text.split_once(' ')?;
        Some(Self {
            upto: revision_number(upto).ok()?,
            at_ms: previous_number(at_ms).ok()?,
        })
    }

    fn read(
        admission: &impl Reservations,
        path: &Path,
        key: &[u8; 32],
    ) -> Result<Option<Self>, Failure> {
        let text = notes::SEEN.known(admission, path, key)?;
        Ok(text.as_deref().and_then(Self::parse))
    }
}

/// "Mark all as seen": all up to the newest landing that the page showed.
pub(super) fn submit(
    admission: &impl Reservations,
    path: &Path,
    value: &str,
) -> Result<After, Failure> {
    let upto = revision_number(value)?;
    let key = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut last = 0;
        db.query("last_landing", &[], |r| {
            last = number(&r, 0)?;
            Ok(())
        })?;
        if upto > last {
            return Err(refs::Error::Stale.into());
        }
        Ok(Seen::key(db))
    })?;
    // A page from before takes nothing back.
    if Seen::read(admission, path, &key)?.is_some_and(|seen| upto <= seen.upto) {
        return Ok(After::Landed);
    }
    let mut buf = [0; 48];
    let text = format_into(
        &mut buf,
        format_args!("{upto} {}\n", checks::timestamp_ms()),
    )
    .map_err(|_| invalid())?;
    notes::SEEN.keep(path, &key, text.as_bytes())?;
    Ok(After::Landed)
}

/// The queue's link here, with how many are new.
pub(super) fn link(page: &mut Page<'_, impl Reservations>, path: &Path) -> Result<(), Failure> {
    let mut new = 0;
    connect(|db| {
        let Some(seen) = Seen::read(page.admission, path, &Seen::key(db))? else {
            return Ok(());
        };
        db.query("landed_after", &[Arg::Value(Uint(seen.upto))], |_| {
            new += 1;
            Ok(())
        })
    })?;
    page.text(r#"<a href="?landed">Landed"#)?;
    match new {
        0 => {}
        // What the query returns at most.
        32 => page.text(" (32 or more new)")?,
        n => page.markup(format_args!(" ({n} new)"))?,
    }
    Ok(page.text("</a>")?)
}

/// What one landing changed, from main's own history.
struct Changed {
    commits: Vec<td_git::pack::Revision>,
    files: usize,
    lines: Option<stat::Totals>,
    /// They were counted now and noted.
    counted: bool,
    /// The entries of main's policy that it touches, a line each.
    kept: Vec<u8>,
}

impl Changed {
    /// None for what main no longer has, or is more than one page may read.
    fn read<A: Reservations>(
        admission: &A,
        path: &Path,
        format: Format,
        main: &mut Reader<'_, A>,
        landing: &Landing,
        rules: Option<&standing::Rules>,
        budget: &mut Option<stat::PageBudget>,
    ) -> Result<Option<Self>, Failure> {
        match Self::look(admission, path, format, main, landing, rules, budget) {
            Err(Failure::Pack(Error::Limit | Error::Exceeds(_))) => Ok(None),
            other => other,
        }
    }

    fn look<A: Reservations>(
        admission: &A,
        path: &Path,
        format: Format,
        main: &mut Reader<'_, A>,
        landing: &Landing,
        rules: Option<&standing::Rules>,
        budget: &mut Option<stat::PageBudget>,
    ) -> Result<Option<Self>, Failure> {
        if !main.contains(landing.to)? || !main.contains(landing.from)? {
            return Ok(None);
        }
        let mut commits = Vec::new();
        main.own(None, landing.to, Some(landing.from), &mut commits)?;
        let mut raw = Vec::new();
        main.diff_between(Some(landing.from), landing.to, &mut raw)?;
        let mut kept = Vec::new();
        diff::each_path(&raw, |path| {
            let Some(entry) = rules.and_then(|rules| rules.keeps(path)) else {
                return Ok(());
            };
            if !kept.split(|b| *b == b'\n').any(|k| k == entry.as_bytes()) {
                for part in [entry.as_bytes(), b"\n"] {
                    td_alloc::extend_from_slice_in(admission, &mut kept, part)
                        .map_err(|_| refs::Error::Allocation)?;
                }
            }
            Ok(())
        })?;
        let known = notes::SIZE.known(admission, path, &landing.ticket)?;
        let known = known.as_deref().and_then(stat::Totals::parse);
        if let Some(lines) = known {
            return Ok(Some(Self {
                commits,
                files: lines.files,
                lines: Some(lines),
                counted: false,
                kept,
            }));
        }
        // Counting reads each file whole, so it is done once. One that takes
        // a page's budget for itself alone gets no better by another try.
        // Its clock starts with the first that is counted.
        let budget = budget.get_or_insert_with(stat::PageBudget::starting_now);
        let alone = budget.untouched();
        let lines = diff::count(admission, format, main, &raw, budget)?;
        let done = alone || lines.complete();
        if done {
            let mut buf = [0; 96];
            // Without it, as on a full disk, the next page counts again.
            let _ = notes::SIZE.put(path, &landing.ticket, lines.record(&mut buf)?);
        }
        Ok(Some(Self {
            commits,
            files: lines.files,
            lines: done.then_some(lines),
            counted: done,
            kept,
        }))
    }
}

pub(super) fn show(
    page: &mut Page<'_, impl Reservations>,
    path: &Path,
    before: Option<&str>,
    paired: bool,
) -> Result<(), Failure> {
    let before = before.map(revision_number).transpose()?;
    let admission = page.admission;
    let (objects, format, head, (list, next), key, issues) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let key = Seen::key(db);
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head =
                read_head(admission, db, format, MAIN, None)?.ok_or(Failure::MissingBranch)?;
            let end = end(db)?;
            let from = before.map_or(end, |before| before.min(end));
            let mut found = rows(admission, db, format, from)?;
            for landing in &mut found.0 {
                landing.when(db)?;
            }
            date(&mut found.0);
            for landing in &mut found.0 {
                landing.fill(admission, db, format)?;
            }
            let issues = match paired {
                true => forward::about(admission, db, &found.0)?,
                false => Vec::new(),
            };
            Ok((objects, format, head, found, key, issues))
        })
    })?;
    let seen = Seen::read(admission, path, &key)?;
    page.text(r#"<div class="row"><h1>Landed</h1><nav class="tools">"#)?;
    if before.is_some() {
        page.text(r#"<a href="?landed">The newest</a>"#)?;
    }
    page.text(r#"<a href="?">Review queue</a></nav></div>"#)?;
    let Some(newest) = list.first().map(|l| l.generation) else {
        page.text(match before {
            Some(_) => "<p>Nothing landed in this stretch.</p>",
            None => "<p>Nothing has landed yet.</p>",
        })?;
        return earlier(page, next);
    };
    if before.is_none() {
        mark(page, seen, newest, &list)?;
    }
    let mut buf = [0; 64];
    let tip = checked_tip(format, MAIN, schedule::hex(&mut buf, head.id)?, &head)?;
    objects.inspect(admission, &head, tip, |main| {
        let rules = standing::rules_at(main, head.id)?;
        let mut budget = None;
        let mut room = (PARTS, FINDINGS);
        let mut day = None;
        let mut counted = false;
        for landing in &list {
            let changed = Changed::read(
                admission,
                path,
                format,
                main,
                landing,
                rules.as_ref(),
                &mut budget,
            )?;
            counted |= changed.as_ref().is_some_and(|c| c.counted);
            if day != Some(Day::of(landing.at_ms)) {
                day = Some(Day::of(landing.at_ms));
                page.markup(format_args!("<h2>{}</h2>", Day::of(landing.at_ms)))?;
            }
            let new = seen.is_some_and(|seen| landing.generation > seen.upto);
            entry(page, &objects, landing, changed.as_ref(), new, &mut room)?;
            // Issues are on the paired site only.
            if paired {
                forward::entry(page, landing, &issues, before)?;
            }
            page.text("</section>")?;
        }
        if counted {
            // Without it the old ones go another time.
            let _ = notes::SIZE.expire(path);
        }
        Ok(())
    })?;
    earlier(page, next)
}

fn earlier(page: &mut Page<'_, impl Reservations>, next: Option<u64>) -> Result<(), Failure> {
    if let Some(before) = next {
        page.markup(format_args!(
            r#"<nav class="groups"><a href="?landed={before}">Earlier landings</a></nav>"#
        ))?;
    }
    Ok(())
}

/// What is new, and the button that says all was seen.
fn mark(
    page: &mut Page<'_, impl Reservations>,
    seen: Option<Seen>,
    newest: u64,
    list: &[Landing],
) -> Render {
    page.text(r#"<div class="overview" id="seen">"#)?;
    match seen {
        None => page.text(
            "<p>Nothing is marked as new yet. Press this, and what lands from then on is.</p>",
        )?,
        Some(seen) => {
            let new = list.iter().filter(|l| l.generation > seen.upto).count();
            let more = if new == PAGE { " or more" } else { "" };
            let when = overrides::Utc(seen.at_ms);
            if new == 0 {
                return page.markup(format_args!(
                    "Nothing new since you marked all as seen, {when}.</div>"
                ));
            }
            page.markup(format_args!(
                "<p><strong>{new}{more} new</strong> since you marked all as seen, {when}.</p>"
            ))?;
        }
    }
    page.markup(format_args!(
        r#"<form method="post" action="?"><button name="seen" value="{newest}">Mark all as seen</button></form></div>"#
    ))
}

/// A day by the forge's clock, or that no time was recorded.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Day(u64);

const DAY_MS: u64 = 86_400_000;

impl Day {
    fn of(at_ms: u64) -> Self {
        Self(at_ms / DAY_MS)
    }
}

impl std::fmt::Display for Day {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: &[&str] = &[
            // The epoch was a Thursday.
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
        ];
        let name = usize::try_from(self.0 % 7).ok().and_then(|i| NAMES.get(i));
        let Some(name) = name.filter(|_| self.0 > 0) else {
            return f.write_str("Before times were recorded");
        };
        let mut buf = [0; 32];
        let at = overrides::Utc(self.0.saturating_mul(DAY_MS));
        let date = format_into(&mut buf, format_args!("{at:#}")).map_err(|_| std::fmt::Error)?;
        let date = date.split_once('T').map_or(date, |(date, _)| date);
        write!(f, "{name}, {date}")
    }
}

/// The time of day that a landing's own line has.
fn hour(page: &mut Page<'_, impl Reservations>, landing: &Landing) -> Render {
    if landing.at_ms < DAY_MS {
        return Ok(());
    }
    let mut buf = [0; 32];
    let at = overrides::Utc(landing.at_ms);
    let time = format_into(&mut buf, format_args!("{at}")).map_err(|_| Error::Limit)?;
    let time = time.split_once(' ').map_or(time, |(_, time)| time);
    page.text(if landing.exact { "" } else { "after " })?;
    page.markup(format_args!("{time} &middot; "))
}

fn entry(
    page: &mut Page<'_, impl Reservations>,
    objects: &Objects,
    landing: &Landing,
    changed: Option<&Changed>,
    new: bool,
    room: &mut (usize, usize),
) -> Render {
    let push = diff::Of::Push(landing.revision);
    page.markup(format_args!(
        r#"<section class="landing" id="c{}"><h3>"#,
        forward::Short(landing.to)
    ))?;
    if new {
        page.text(r#"<span class="badge good">New</span> "#)?;
    }
    page.markup(format_args!(r#"<a href="?{push}">"#))?;
    let commits = changed.map_or(&[][..], |changed| &changed.commits);
    let first = commits.first();
    match first {
        Some(first) => subject(page, first)?,
        None => branch(page, &landing.topic)?,
    }
    page.text("</a></h3>")?;
    if let Some(changed) = changed.filter(|c| !c.kept.is_empty()) {
        page.text(r#"<p class="kept"><strong>Changes what you keep for yourself:</strong> "#)?;
        let kept = changed.kept.split(|b| *b == b'\n');
        for (at, entry) in kept.filter(|k| !k.is_empty()).enumerate() {
            page.text(if at == 0 { "<code>" } else { ", <code>" })?;
            page.review_text(entry, false)?;
            page.text("</code>")?;
        }
        page.text("</p>")?;
    }
    page.text("<p><small>")?;
    if first.is_some() {
        branch(page, &landing.topic)?;
        page.text(" &middot; ")?;
    }
    short(page, landing.to)?;
    page.text(" &middot; ")?;
    hour(page, landing)?;
    match changed {
        Some(changed) => size(page, changed)?,
        None => page.text("Main no longer has it, or it is too large to show here")?,
    }
    page.text("<br>")?;
    page.text(match landing.by {
        By::Policy => "The policy approved it",
        By::Owner => "You approved it",
        By::Hand { unchecked: false } => "Landed by hand",
        By::Hand { unchecked: true } => "Landed by hand without checks",
    })?;
    page.text(landing.stood)?;
    if !landing.whole {
        page.text(". Only the first commits of the push")?;
    }
    if !landing.with.is_empty() {
        page.text(". Checked together with ")?;
        automatic::names(page, landing.with.iter().map(String::as_str))?;
    }
    page.text(".</small></p>")?;
    if let Some(review) = landing.review() {
        opinions::told(page, objects, review, room)?;
    }
    let more = commits.len().saturating_sub(1);
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        page.markup(format_args!(
            "<details><summary>{more} more commit{s}</summary><ul>"
        ))?;
        for commit in commits.iter().skip(1).take(COMMITS) {
            page.text("<li>")?;
            subject(page, commit)?;
            page.text("</li>")?;
        }
        if let Some(rest) = more.checked_sub(COMMITS).filter(|n| *n > 0) {
            page.markup(format_args!("<li>and {rest} more</li>"))?;
        }
        page.text("</ul></details>")?;
    }
    page.markup(format_args!(
        r#"<div class="tools"><a href="?{push}">See the changes</a><a href="?history={}">Decision history</a></div>"#,
        Id::Sha256(landing.ticket)
    ))
}

fn subject(page: &mut Page<'_, impl Reservations>, commit: &td_git::pack::Revision) -> Render {
    let message = diff::message(&commit.body).ok();
    let line = message.and_then(|m| m.lines().next());
    diff::excerpt(page, diff::subject(line))?;
    Ok(())
}

fn size(page: &mut Page<'_, impl Reservations>, changed: &Changed) -> Render {
    let s = if changed.files == 1 { "" } else { "s" };
    page.markup(format_args!("{} file{s}", changed.files))?;
    match &changed.lines {
        Some(lines) => lines.brief(page),
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn days_have_their_names() {
        for (at_ms, says) in [
            (0, "Before times were recorded"),
            (DAY_MS, "Friday, 1970-01-02"),
            (1_798_476_128_987, "Monday, 2026-12-28"),
            (1_798_502_400_000 - 1, "Monday, 2026-12-28"),
            (1_798_502_400_000, "Tuesday, 2026-12-29"),
        ] {
            assert_eq!(Day::of(at_ms).to_string(), says, "{at_ms}");
        }
    }

    pub(super) fn landing(generation: u64, at_ms: u64, exact: bool) -> Landing {
        let id = |n| Id::Sha1([n; 20]);
        Landing {
            generation,
            ticket: [0; 32],
            topic: "refs/heads/work/a, commit b".to_owned(),
            revision: 1,
            whole: true,
            from: id(1),
            to: id(0xab),
            read: [id(2), id(3)],
            stood: "",
            by: By::Policy,
            at_ms,
            exact,
            with: Vec::new(),
            reviews: Vec::new(),
        }
    }

    #[test]
    fn a_landing_by_hand_is_no_older_than_the_one_before_it() {
        let times = |of: &[(u64, bool)]| {
            let mut list: Vec<_> = of.iter().map(|(at, e)| landing(1, *at, *e)).collect();
            date(&mut list);
            list.iter().map(|l| l.at_ms).collect::<Vec<_>>()
        };
        assert_eq!(times(&[(3, false), (1, false), (5, true)]), [5, 5, 5]);
        assert_eq!(times(&[(3, true), (9, false), (5, true)]), [3, 9, 5]);
        // The last of a page takes the time of the one below, which is not on it.
        let mut page = [(1, false); PAGE + 1];
        *page.last_mut().unwrap() = (7, true);
        assert_eq!(times(&page), [7; PAGE]);
        assert_eq!(times(&[]), []);
    }

    #[test]
    fn only_a_whole_mark_counts() {
        let seen = |text: &str| Seen::parse(text.as_bytes());
        assert_eq!(
            seen("12 34\n"),
            Some(Seen {
                upto: 12,
                at_ms: 34
            })
        );
        for text in ["", "\n", "12\n", "12 34", "0 34\n", "12 34 5\n", "x 34\n"] {
            assert_eq!(seen(text), None, "{text:?}");
        }
    }
}
