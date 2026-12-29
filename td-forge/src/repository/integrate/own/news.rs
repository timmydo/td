//! What is new on an agent's branches since it last asked: DESIGN.md, "News
//! of an agent's branches".
use super::*;
use opinion::wanted::{self, Progress};
use opinion::{remarks, Review};
use td_primitives::sha::{Digest, Sha256};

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
        let mut hash = Sha256::new();
        // A restored store gives the numbers after its backup out again.
        hash.update(epoch);
        hash.update(what.as_bytes());
        let [a, b, c, d, ..] = hash.finalize();
        Ok(Self(u32::from_be_bytes([a, b, c, d])))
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

/// One branch, as one snapshot saw it.
struct Branch<'a> {
    name: &'a str,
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
        name: &'a str,
    ) -> Result<Self, Failure> {
        let mut buf = [0; 256];
        let topic = issues::branch(name, &mut buf)?;
        if !receive::covers(grant, topic) {
            return Err(Failure::AccessDenied);
        }
        let revision = by_name::newest(db, topic)?.ok_or(Failure::MissingBranch)?;
        let end = match by_name::ended(db, topic, revision)? {
            Some((_, true)) => End::Landed,
            Some((_, false)) => End::Gone,
            None if remarks::is_open(db, topic, revision)? => End::Open,
            None => End::Replaced,
        };
        let began = remarks::began(db, topic, revision)?;
        let mut side = |owner| remarks::side(admission, db, topic, owner, (began, revision));
        Ok(Self {
            name: short(name),
            revision,
            end,
            said: [side(true)?, side(false)?],
            reviews: opinion::read(admission, db, revision)?,
            stuck: None,
        })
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
    out: W,
}

impl<A: Reservations, W: Write> Teller<'_, A, W> {
    /// Note a thing. Whether it is news.
    fn note(&mut self, word: Word) -> Result<bool, Failure> {
        td_alloc::push_in(self.admission, &mut self.mark, word)
            .map_err(|_| refs::Error::Allocation)?;
        let new = !self.known.contains(&word);
        self.told |= new;
        Ok(new)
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

    fn comments(&mut self, branch: &Branch<'_>, said: &[remarks::Remark]) -> Result<(), Failure> {
        let name = branch.name;
        // A hold ends with the push it is of.
        let holds = |r: &remarks::Remark| {
            matches!(branch.end, End::Open)
                && r.at.revision == branch.revision
                && r.hold == remarks::Hold::Held
        };
        let (mut count, mut newest, mut held) = (0, None, None);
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
        Ok(writeln!(self.out)?)
    }

    fn branch(&mut self, branch: &Branch<'_>, look: Option<&order::Look>) -> Result<(), Failure> {
        let (name, revision) = (branch.name, branch.revision);
        for said in &branch.said {
            self.comments(branch, said)?;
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
            End::Open => match look {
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

/// `news PROJECT [since=MARK] BRANCH...`: what the caller was not told yet,
/// and the mark that says so the next time. It answers at once.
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
            None => td_alloc::push_in(admission, &mut names, word).map_err(refused)?,
        }
    }
    if names.is_empty() {
        return Err(Failure::Usage);
    }
    // One snapshot for all, which ends before anything is sent.
    let mut at = "";
    let read = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let (grant, _) = ssh::authorized(db, admission, actor, format)?;
            let mut branches = Vec::new();
            for name in &names {
                at = name;
                let branch = Branch::read(admission, db, &grant, name)?;
                td_alloc::push_in(admission, &mut branches, branch).map_err(refused)?;
            }
            Ok((epoch, branches))
        })
    });
    let named = matches!(
        read,
        Err(Failure::MissingBranch | Failure::AccessDenied | Failure::Usage)
    );
    if named && !at.is_empty() {
        let _ = writeln!(io::stderr(), "td-forge: {at}:");
    }
    let (epoch, mut branches) = read?;
    let open = branches.iter().any(|b| matches!(b.end, End::Open));
    let look = match open {
        true => Some(order::Look::new(admission, path)?),
        false => None,
    };
    // All is read before anything is sent.
    let halted = |l: &&order::Look| branches.iter().any(|b| b.halted(l).is_some());
    if let Some(look) = look.as_ref().filter(halted) {
        connect(|db| {
            db.snapshot(|db| {
                let away = wanted::long_away(db)?;
                for branch in &mut branches {
                    if let Some(stands) = branch.halted(look) {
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
        out,
    };
    for branch in &branches {
        teller.branch(branch, look.as_ref())?;
    }
    if !teller.told {
        return Err(Failure::NoNews);
    }
    let Teller { mark, mut out, .. } = teller;
    let mut start = "mark ";
    for word in mark {
        write!(out, "{start}{word}")?;
        start = ",";
    }
    writeln!(out)?;
    Ok(out.flush()?)
}
