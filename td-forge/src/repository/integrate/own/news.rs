//! What is new on an agent's branches since it last asked: DESIGN.md, "News
//! of an agent's branches".
use super::*;
use opinion::wanted::{self, Progress};
use opinion::{remarks, Review};
use td_primitives::sha::{Digest, Sha256};
mod issue;

const SINCE: &str = "since=";

/// The name of one thing that can be news. The caller hands back those it
/// was told of, so the forge keeps nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct Word(u32);

impl Word {
    fn of(epoch: &[u8; 16], what: std::fmt::Arguments<'_>) -> Result<Self, Failure> {
        // A reviewer's name or a job's number is the longest part.
        let mut buf = [0; 256];
        let what = format_into(&mut buf, what).map_err(|_| invalid())?;
        Ok(Self::hash(epoch, &[what]))
    }

    fn hash(epoch: &[u8; 16], parts: &[&str]) -> Self {
        let mut hash = Sha256::new();
        // A restored store gives the numbers after its backup out again.
        hash.update(epoch);
        for part in parts {
            hash.update(part.as_bytes());
        }
        let [a, b, c, d, ..] = hash.finalize();
        Self(u32::from_be_bytes([a, b, c, d]))
    }

    /// Of an issue's area, title and description. The first two are lines.
    fn text(
        epoch: &[u8; 16],
        number: u64,
        [area, title, rest]: [&str; 3],
    ) -> Result<Self, Failure> {
        let mut buf = [0; 32];
        let number =
            format_into(&mut buf, format_args!("text {number} ")).map_err(|_| invalid())?;
        let parts = [number, area, "\n", title, "\n", rest];
        Ok(Self::hash(epoch, &parts))
    }

    pub(in super::super) fn comment(epoch: &[u8; 16], at: remarks::At) -> Result<Self, Failure> {
        Self::of(
            epoch,
            format_args!("comment {} {}", at.revision, at.ordinal),
        )
    }

    /// Of a comment and every one before it on its side of the PR: they are
    /// numbered in the order they were written.
    fn through(epoch: &[u8; 16], at: remarks::At) -> Result<Self, Failure> {
        Self::of(
            epoch,
            format_args!("through {} {}", at.revision, at.ordinal),
        )
    }

    fn parse(s: &str) -> Option<Self> {
        let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        let whole = s.len() == 8 && s.bytes().all(hex);
        let word = u32::from_str_radix(s, 16).ok();
        word.filter(|_| whole).map(Self)
    }
}

impl std::fmt::Display for Word {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:08x}", self.0)
    }
}

/// How a branch's newest push stands.
enum End {
    Open,
    Landed,
    /// Deleted, also by a new name for the same commits.
    Gone,
    /// An operator put other commits there.
    Replaced,
}

/// What a caller wants to hear of a branch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Of {
    /// All that its author has to know.
    All,
    /// Its next pushes and its end.
    Pushes,
    End,
}

/// One word of a question.
#[derive(Clone, Copy)]
enum Asked<'a> {
    Branch(&'a str, Of),
    /// And whether only its end counts.
    Issue(u64, bool),
}

impl<'a> Asked<'a> {
    /// `#` begins a comment in a shell, so there is a word for that too. A
    /// branch of such a name goes by `refs/heads/`.
    fn parse(word: &'a str) -> Result<Self, Failure> {
        let (end, rest) = match word.strip_prefix("end=") {
            Some(rest) => (true, rest),
            None => (false, word),
        };
        let digits = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let number = rest.strip_prefix('#').filter(digits);
        if let Some(number) = rest.strip_prefix("issue=").or(number) {
            return Ok(Self::Issue(issues::whole(number)?, end));
        }
        Ok(match rest.strip_prefix("push=").filter(|_| !end) {
            Some(name) => Self::Branch(name, Of::Pushes),
            None => Self::Branch(rest, if end { Of::End } else { Of::All }),
        })
    }
}

/// The name, without the word before it: a forge that did not know that word
/// gives it back.
impl std::fmt::Display for Asked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Branch(name, _) => f.write_str(name),
            Self::Issue(number, _) => write!(f, "issue {number}"),
        }
    }
}

enum Thing<'a> {
    Branch(Branch<'a>),
    Issue(issue::Issue),
}

impl<'a> Thing<'a> {
    /// A branch that is open and of which all is asked.
    fn whole(&self) -> Option<&Branch<'a>> {
        match self {
            Self::Branch(b) if b.of == Of::All && matches!(b.end, End::Open) => Some(b),
            _ => None,
        }
    }
}

/// One branch, as one snapshot saw it.
struct Branch<'a> {
    name: &'a str,
    of: Of,
    tip: SmallText<64>,
    revision: u64,
    end: End,
    /// The owner's comments on the PR, then the agents'.
    said: [Vec<remarks::Remark>; 2],
    reviews: Vec<Review>,
    /// A review that does not come by itself, and when it was asked for.
    stuck: Option<(Progress, u64)>,
}

fn short(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

impl<'a> Branch<'a> {
    fn read(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        grant: &str,
        (name, of): (&'a str, Of),
    ) -> Result<Self, Failure> {
        let mut buf = [0; 256];
        let topic = issues::branch(name, &mut buf)?;
        if !receive::covers(grant, topic) {
            return Err(Failure::AccessDenied);
        }
        let mut push = None;
        db.query("newest_push", &[Arg::Value(Text(topic))], |r| {
            let tip = SmallText::copy(text(&r, 1)?).ok_or_else(invalid)?;
            push = Some((number(&r, 0)?, tip));
            Ok(())
        })?;
        let (revision, tip) = push.ok_or(Failure::MissingBranch)?;
        let end = match by_name::ended(db, topic, revision)? {
            Some((_, true)) => End::Landed,
            Some((_, false)) => End::Gone,
            None if remarks::is_open(db, topic, revision)? => End::Open,
            None => End::Replaced,
        };
        let mut read = Self {
            name: short(name),
            of,
            tip,
            revision,
            end,
            said: [Vec::new(), Vec::new()],
            reviews: Vec::new(),
            stuck: None,
        };
        if of == Of::All {
            let began = remarks::began(db, topic, revision)?;
            let mut side = |owner| remarks::side(admission, db, topic, owner, (began, revision));
            read.said = [side(true)?, side(false)?];
            read.reviews = opinion::read(admission, db, revision)?;
        }
        Ok(read)
    }

    /// How the review asked for stands, if it may be stuck.
    fn halted(&self, look: &order::Look) -> Option<Progress> {
        let mut items = look.queue.items.iter();
        let stands = items.find(|i| i.revision == self.revision)?.review;
        matches!(stands, Progress::Failed | Progress::Offline).then_some(stands)
    }
}

/// Tells what the caller does not know, and collects what there is.
struct Teller<'a, A, W> {
    admission: &'a A,
    epoch: [u8; 16],
    known: Vec<Word>,
    mark: Vec<Word>,
    told: bool,
    /// The mark now says where the caller begins to hear of something.
    fresh: bool,
    out: W,
}

impl<A: Reservations, W: Write> Teller<'_, A, W> {
    fn word(&self, what: std::fmt::Arguments<'_>) -> Result<Word, Failure> {
        Word::of(&self.epoch, what)
    }

    /// Put a thing on the mark. Whether the caller knew it.
    fn keep(&mut self, word: Word) -> Result<bool, Failure> {
        if !self.mark.contains(&word) {
            td_alloc::push_in(self.admission, &mut self.mark, word)
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(self.known.contains(&word))
    }

    /// Note a thing. Whether it is news, once where a question names it twice.
    fn note(&mut self, word: Word) -> Result<bool, Failure> {
        let new = !self.mark.contains(&word) && !self.known.contains(&word);
        self.keep(word)?;
        self.told |= new;
        Ok(new)
    }

    /// Whether the branch was pushed since the caller was told where it was.
    fn pushed(&mut self, branch: &Branch<'_>) -> Result<(), Failure> {
        let name = branch.name;
        let watched = self.keep(self.word(format_args!("pushes {name}"))?)?;
        let same = self.keep(self.word(format_args!("push {name} {}", branch.revision))?)?;
        if !watched {
            self.fresh = true;
        } else if !same && matches!(branch.end, End::Open) {
            self.told = true;
            writeln!(
                self.out,
                "{name}: pushed again, now {}",
                branch.tip.as_str()
            )?;
        }
        Ok(())
    }

    fn say(
        &mut self,
        name: &str,
        word: std::fmt::Arguments<'_>,
        text: std::fmt::Arguments<'_>,
    ) -> Result<(), Failure> {
        let word = Word::of(&self.epoch, word)?;
        if self.note(word)? {
            writeln!(self.out, "{name}: {text}")?;
        }
        Ok(())
    }

    /// `item` is the push in the queue, if it is open.
    fn comments(
        &mut self,
        branch: &Branch<'_>,
        said: &[remarks::Remark],
        item: Option<&queue::Item>,
    ) -> Result<(), Failure> {
        let name = branch.name;
        // A hold ends with the push it is of.
        let holds = |r: &remarks::Remark| {
            matches!(branch.end, End::Open)
                && r.at.revision == branch.revision
                && r.hold == remarks::Hold::Held
        };
        let (mut count, mut newest, mut held, mut accepted) = (0, None, None, false);
        if let Some(last) = said.first() {
            let word = Word::through(&self.epoch, last.at)?;
            td_alloc::push_in(self.admission, &mut self.mark, word)
                .map_err(|_| refs::Error::Allocation)?;
        }
        for remark in said {
            if self.known.contains(&Word::through(&self.epoch, remark.at)?) {
                break;
            }
            // The caller's own, which it was given a word for.
            if self.known.contains(&Word::comment(&self.epoch, remark.at)?) {
                continue;
            }
            count += 1;
            newest = newest.or(Some(remark));
            held = held.or(Some(remark).filter(|r| holds(r)));
            accepted |= item.is_some_and(|i| remark.counts(branch.revision, i.gate));
        }
        // Told also to a caller that knew the comment, which this does not
        // change. Until the push is prepared again its gate says nothing.
        let sent_back = item.is_some_and(|i| {
            let stale = i.prepared.as_ref().is_none_or(|p| p.state == "stale");
            i.disposition == "pending" && !stale && i.gate.wait
        });
        let back = said
            .iter()
            .find(|r| r.at.revision == branch.revision && r.accepts())
            .filter(|_| sent_back);
        if let Some(back) = back {
            self.say(
                name,
                format_args!("back {} {}", back.at.revision, back.at.ordinal),
                format_args!("the push is no longer accepted despite its review: push the fix"),
            )?;
        }
        let Some(newest) = newest else {
            return Ok(());
        };
        self.told = true;
        let (by, author) = (newest.by(), newest.author.as_str());
        let at = overrides::Utc(newest.at_ms);
        match count {
            1 => write!(self.out, "{name}: a comment by {by} {author} at {at}")?,
            n => write!(
                self.out,
                "{name}: {n} comments, the newest by {by} {author} at {at}"
            )?,
        }
        if let Some(held) = held {
            let (by, author) = (held.by(), held.author.as_str());
            write!(self.out, "; {by} {author} holds the push until it is fixed")?;
        }
        if accepted {
            write!(
                self.out,
                "; the owner accepted the push despite its review, so its findings need no push"
            )?;
        }
        Ok(writeln!(self.out)?)
    }

    fn branch(&mut self, branch: &Branch<'_>, look: Option<&order::Look>) -> Result<(), Failure> {
        let (name, revision) = (branch.name, branch.revision);
        if branch.of == Of::Pushes {
            self.pushed(branch)?;
        }
        // The queue is of a moment later, so it can have another push.
        let item = look.filter(|_| branch.of == Of::All && matches!(branch.end, End::Open));
        let item = item.and_then(|l| l.queue.items.iter().find(|i| i.revision == revision));
        for said in &branch.said {
            self.comments(branch, said, item)?;
        }
        for r in branch.reviews.iter().filter(|r| r.latest) {
            let reviewer = r.reviewer.as_str();
            self.say(
                name,
                format_args!("review {revision} {reviewer} {}", r.ordinal()),
                format_args!("a review by {reviewer}: {}", r.verdict.name()),
            )?;
        }
        let over = match branch.end {
            End::Open => match look.filter(|_| branch.of == Of::All) {
                Some(look) => return self.stands(branch, look),
                None => return Ok(()),
            },
            End::Landed => "landed",
            End::Gone => "gone: the branch was deleted and did not land",
            End::Replaced => "gone: an operator replaced the branch; push it again",
        };
        self.say(
            name,
            format_args!("over {revision}"),
            format_args!("{over}"),
        )
    }

    /// What keeps the push from landing until its author does something.
    fn stands(&mut self, branch: &Branch<'_>, look: &order::Look) -> Result<(), Failure> {
        let (name, revision) = (branch.name, branch.revision);
        let mut items = look.queue.items.iter();
        // The queue is of a moment later, so it can have another push.
        let Some(item) = items.find(|i| i.revision == revision) else {
            return Ok(());
        };
        let mark = look.marks.iter().find(|m| m.consent.topic == item.name);
        let state = review::status_of(item, mark).1;
        let stop = match state {
            "conflict" => "conflicts with main",
            "clash" => "conflicts with the PR below it",
            "nonlinear" => "has a merge commit, which the forge does not land",
            "headers" => "has a commit with headers that the forge does not land",
            "empty" => "main has all of its changes already",
            "changes" => "the owner asks for changes",
            "deferred" => "the owner put it off",
            "rejected" => "the owner rejected it",
            _ => "",
        };
        if !stop.is_empty() {
            let word = format_args!("stop {revision} {state}");
            return self.say(name, word, format_args!("{stop}"));
        }
        if matches!(state, "stale" | "landed" | "approved" | "overridden") {
            return Ok(());
        }
        let awaits = &item.gate.awaits;
        if awaits.holds() {
            match awaits.open() {
                // Known once for all pushes: its author named the issue.
                Some((n, ..)) => self.say(
                    name,
                    format_args!("after {n} {name}"),
                    format_args!("{awaits:#}"),
                )?,
                None => self.say(
                    name,
                    format_args!("after-none {revision}"),
                    format_args!("{awaits:#}"),
                )?,
            }
        }
        if let Some(own) = awaits.own() {
            let word = format_args!("after-own {revision}");
            self.say(name, word, format_args!("{own}"))?;
        }
        if let Some((stands, asked)) = branch.stuck {
            let text = match stands {
                Progress::Failed => "the review failed; ask again with review-request",
                _ => "no reviewer has been online for a while; tell the owner",
            };
            let word = format_args!("review-{} {revision} {asked}", stands.name());
            self.say(name, word, format_args!("{text}"))?;
        }
        // One on another PR has a stale candidate until that one is prepared.
        let Some(p) = item.prepared.as_ref().filter(|p| p.state != "stale") else {
            return Ok(());
        };
        let later = mark.and_then(|m| m.waits.as_ref()).map(|m| &m.check);
        let checks = [Some(&p.checks.full), p.checks.record.as_ref(), later];
        // A first failure that runs again is none yet.
        let mut checks = checks.into_iter().enumerate();
        let failed = checks.find_map(|(i, c)| c.filter(|c| c.failed()).map(|c| (i, c)));
        let Some((which, check)) = failed else {
            return Ok(());
        };
        let Some(job) = check.job.map(Id::Sha256) else {
            // The operator recorded it by hand, so no job wrote anything.
            return self.say(
                name,
                format_args!("check {revision} {which} {}", check.attempt),
                format_args!("a check failed, which the operator recorded by hand"),
            );
        };
        let word = format_args!("check {revision} {job}");
        match check.given_up() {
            true => self.say(
                name,
                word,
                format_args!("a check was lost too often; only the owner can start it again"),
            ),
            false => self.say(
                name,
                word,
                format_args!("a check failed: check-output {job}"),
            ),
        }
    }
}

/// `news PROJECT [since=MARK] WHAT...`: what the caller was not told yet of
/// branches and issues, and the mark that says so the next time. It answers at
/// once.
pub(super) fn tell<'a>(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    words: impl Iterator<Item = &'a str>,
    out: impl Write,
) -> Result<(), Failure> {
    let done = ask(admission, path, actor, words, out);
    match done {
        Err(e) if by_name::unanswered(&e) => {
            let _ = writeln!(io::stderr(), "td-forge: the database does not answer now");
            Err(Failure::Later)
        }
        done => done,
    }
}

fn ask<'a>(
    admission: &impl Reservations,
    path: &Path,
    actor: &str,
    words: impl Iterator<Item = &'a str>,
    out: impl Write,
) -> Result<(), Failure> {
    let refused = |_| refs::Error::Allocation;
    let (mut known, mut names) = (Vec::new(), Vec::new());
    for word in words {
        match word.strip_prefix(SINCE).filter(|_| names.is_empty()) {
            // A comment's word is added to a mark, so there can be several.
            Some(mark) => {
                for word in mark.split(',').filter(|w| !w.is_empty()) {
                    let word = Word::parse(word).ok_or(Failure::Usage)?;
                    td_alloc::push_in(admission, &mut known, word).map_err(refused)?;
                }
            }
            None => {
                let asked = Asked::parse(word).inspect_err(|_| {
                    let _ = writeln!(io::stderr(), "td-forge: no issue has the number in {word}");
                })?;
                td_alloc::push_in(admission, &mut names, asked).map_err(refused)?;
            }
        }
    }
    if names.is_empty() {
        return Err(Failure::Usage);
    }
    // One snapshot for all, which ends before anything is sent.
    let mut at = None;
    let read = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (grant, _) = ssh::authorized(db, admission, actor, format)?;
            let mut things = Vec::new();
            for asked in &names {
                at = Some(asked);
                let thing = match *asked {
                    Asked::Branch(name, of) => {
                        Thing::Branch(Branch::read(admission, db, &grant, (name, of))?)
                    }
                    Asked::Issue(number, end) => {
                        Thing::Issue(issue::Issue::read(db, &epoch, number, end)?)
                    }
                };
                td_alloc::push_in(admission, &mut things, thing).map_err(refused)?;
            }
            Ok((epoch, things))
        })
    });
    let named = matches!(
        read,
        Err(Failure::MissingBranch
            | Failure::AccessDenied
            | Failure::Usage
            | Failure::Issue(issues::Refused::Missing))
    );
    if let Some(at) = at.filter(|_| named) {
        let _ = writeln!(io::stderr(), "td-forge: {at}:");
    }
    let (epoch, mut things) = read?;
    let look = match things.iter().any(|t| t.whole().is_some()) {
        true => Some(order::Look::new(admission, path)?),
        false => None,
    };
    // All is read before anything is sent.
    let halted = |l: &&order::Look| {
        let mut whole = things.iter().filter_map(Thing::whole);
        whole.any(|b| b.halted(l).is_some())
    };
    if let Some(look) = look.as_ref().filter(halted) {
        connect(|db| {
            db.snapshot(|db| {
                let away = wanted::long_away(db)?;
                for thing in &mut things {
                    let Some(stands) = thing.whole().and_then(|b| b.halted(look)) else {
                        continue;
                    };
                    if let Thing::Branch(branch) = thing {
                        let asked = wanted::stuck(db, branch.revision, stands, away)?;
                        branch.stuck = asked.map(|at| (stands, at));
                    }
                }
                Ok(())
            })
        })?;
    }
    let mut teller = Teller {
        admission,
        epoch,
        known,
        mark: Vec::new(),
        told: false,
        fresh: false,
        out,
    };
    for thing in &things {
        match thing {
            Thing::Branch(branch) => teller.branch(branch, look.as_ref())?,
            Thing::Issue(issue) => teller.issue(issue)?,
        }
    }
    let Teller {
        mark,
        told,
        fresh,
        mut out,
        ..
    } = teller;
    if !told && !fresh {
        return Err(Failure::NoNews);
    }
    let mut start = "mark ";
    for word in mark {
        write!(out, "{start}{word}")?;
        start = ",";
    }
    writeln!(out)?;
    out.flush()?;
    match told {
        true => Ok(()),
        false => Err(Failure::NoNews),
    }
}
