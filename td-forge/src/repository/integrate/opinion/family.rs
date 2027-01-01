//! Reviews that count only from another model family than the authors'
//! (DESIGN.md, "Reviews by another model family").
use super::*;

/// The agents of one candidate that are recorded. More count as unknown.
const MOST: usize = 16;
/// As many of a branch's pushes or commits as one query returns.
const PUSHES: usize = 1024;
const TIPS: u64 = 64;
/// As many pushes of one commit as `tips_before` has.
const OF_ONE: usize = 64;

const AGENT: &str = "agent";
const REVIEWER: &str = "reviewer";

/// A short word for who makes a model, as an operator gave it.
#[derive(Clone, Copy)]
pub(in super::super) struct Family(SmallText<32>);

impl Family {
    fn read(r: &Row<'_>, at: usize) -> Result<Self, Failure> {
        let word = SmallText::copy(text(r, at)?).ok_or_else(invalid)?;
        Ok(Self(word))
    }

    fn parse(word: &str) -> Option<Self> {
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        let good = word.bytes().all(plain) && !word.is_empty() && !word.starts_with('-');
        good.then(|| SmallText::copy(word).map(Self)).flatten()
    }
}

impl PartialEq for Family {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Eq for Family {}

impl std::fmt::Debug for Family {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

/// Which model family a candidate still needs an allowing review of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Lacks {
    /// Who its authors are is not recorded yet.
    Authors,
    /// Of two, and it has none.
    Two,
    /// Of any other than this.
    Other(Family),
}

/// The end of a sentence on the review that it waits for.
impl std::fmt::Display for Lacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authors => f.write_str("; the forge still looks up who wrote it"),
            Self::Two => f.write_str("; it needs reviews by two different model families"),
            Self::Other(has) => write!(
                f,
                "; it needs a review by another model family than {has:?}"
            ),
        }
    }
}

/// What the families say of one candidate, while the switch is on.
#[derive(Clone, Copy)]
pub(in super::super) struct Cross {
    /// The one that all its authors are of.
    own: Option<Family>,
    pub(in super::super) lacks: Option<Lacks>,
}

impl Cross {
    /// The families are asked for, and not looked at yet.
    pub(super) const UNREAD: Self = Self {
        own: None,
        lacks: Some(Lacks::Authors),
    };

    /// Whether a review by this family would be one that counts and is of use.
    pub(super) fn takes(&self, by: Family) -> bool {
        self.own != Some(by)
            && match self.lacks {
                Some(Lacks::Authors) => false,
                Some(Lacks::Other(has)) => has != by,
                Some(Lacks::Two) | None => true,
            }
    }
}

/// Visit the reviewers that ask for work and have a family, with when each
/// last asked.
pub(super) fn reviewers(
    db: &mut Db<'_>,
    mut visit: impl FnMut(&str, Family, u64) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("reviewer_families", &[], |r| {
        visit(text(&r, 0)?, Family::read(&r, 1)?, number(&r, 2)?)
    })
}

/// The family that an operator gave a reviewer.
pub(super) fn of_reviewer(db: &mut Db<'_>, name: &str) -> Result<Option<Family>, Failure> {
    let mut own = None;
    reviewers(db, |reviewer, family, _| {
        if reviewer == name {
            own = Some(family);
        }
        Ok(())
    })?;
    Ok(own)
}

/// Whether the operator's switch is on.
pub(super) fn on(db: &mut Db<'_>) -> Result<bool, Failure> {
    Ok(Switch::load(db, "cross_review")?.on)
}

/// Judge a candidate's gate by the families too, which the caller knows to be
/// asked for. `land_standing` decides the same again.
pub(super) fn judge(db: &mut Db<'_>, ticket: &[u8; 32], gate: &mut Gate) -> Result<(), Failure> {
    let of = [Arg::Value(Bytes(ticket))];
    let (mut authors, mut known) = (0, 0);
    db.query("authors", &of, |_| {
        authors += 1;
        Ok(())
    })?;
    let (mut own, mut mixed) = (None, false);
    db.query("author_families", &of, |r| {
        known += 1;
        let family = Family::read(&r, 1)?;
        mixed |= *own.get_or_insert(family) != family;
        Ok(())
    })?;
    let own = own.filter(|_| authors == known && !mixed);
    let (mut has, mut two) = (None, false);
    db.query("review_families", &of, |r| {
        let family = Family::read(&r, 1)?;
        two |= *has.get_or_insert(family) != family;
        Ok(())
    })?;
    let lacks = match (own, has) {
        _ if two => None,
        _ if authors == 0 => Some(Lacks::Authors),
        (Some(own), Some(has)) if own != has => None,
        (Some(own), _) => Some(Lacks::Other(own)),
        (None, Some(has)) => Some(Lacks::Other(has)),
        (None, None) => Some(Lacks::Two),
    };
    gate.cross = Some(Cross { own, lacks });
    gate.allowed = gate.accepted || (gate.covered && lacks.is_none());
    Ok(())
}

type Author = SmallText<64>;

/// The agents that had a part in a candidate, '' for whoever is none.
struct Authors {
    names: [Option<Author>; MOST + 1],
}

impl Authors {
    fn add(&mut self, name: &str) -> Result<(), Failure> {
        let has = |n: &Option<Author>| n.as_ref().is_some_and(|n| n.as_str() == name);
        if self.names.iter().any(has) {
            return Ok(());
        }
        // The last place is for the one that stands for all others.
        let free = self.names.iter().take(MOST).position(Option::is_none);
        let (at, name) = free.map_or((MOST, ""), |at| (at, name));
        let slot = self.names.get_mut(at).ok_or_else(invalid)?;
        *slot = Some(SmallText::copy(name).ok_or_else(invalid)?);
        Ok(())
    }

    /// Those who pushed the PR that `through`'s push of `topic` belongs to,
    /// up to that push.
    fn pushed(&mut self, db: &mut Db<'_>, topic: &str, through: u64) -> Result<(), Failure> {
        let mut after = began(db, topic, through)?;
        db.query("branch_replaced", &[Arg::Value(Text(topic))], |r| {
            // What an operator put there is no agent's.
            let replaced = number(&r, 0)?;
            if (after + 1..=through).contains(&replaced) {
                after = replaced;
                self.add("")?;
            }
            Ok(())
        })?;
        let range = |after| {
            [
                Arg::Value(Text(topic)),
                Arg::Value(Uint(after)),
                Arg::Value(Uint(through)),
            ]
        };
        db.query("pushed_by_none", &range(after), |_| self.add(""))?;
        loop {
            let (mut count, mut last) = (0, after);
            db.query("pushers", &range(after), |r| {
                count += 1;
                last = number(&r, 0)?;
                self.add(text(&r, 1)?)
            })?;
            if count < PUSHES {
                return Ok(());
            }
            after = last;
        }
    }
}

/// When the PR that a push of `topic` belongs to began: after the branch of
/// that name landed or was removed the last time.
fn began(db: &mut Db<'_>, topic: &str, revision: u64) -> Result<u64, Failure> {
    remarks::began(db, topic, revision)
}

/// The push that first held a commit, as far as the forge knows.
struct Holder {
    position: u64,
    generation: u64,
    topic: stack::Name,
}

/// Who had a part in a candidate: all who pushed the PR, since one may push
/// again what another wrote, and all who pushed the branch that first held one
/// of its commits, up to then. None while its commits are not listed yet.
fn authors(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    ticket: &[u8; 32],
) -> Result<Option<Authors>, Failure> {
    let (format, _) = current(db)?;
    let mut of = None;
    db.query("commits_of", &[Arg::Value(Bytes(ticket))], |r| {
        of = Some((
            stack::named(text(&r, 0)?)?,
            number(&r, 1)?,
            [id(format, &r, 2)?, id(format, &r, 3)?],
            [flag(&r, 4)?, flag(&r, 5)?],
        ));
        Ok(())
    })?;
    let (topic, revision, [through, base], [unlisted, whole]) =
        of.ok_or(Failure::MissingCandidate)?;
    if unlisted {
        return Ok(None);
    }
    let mut all = Authors {
        names: [None; MOST + 1],
    };
    all.pushed(db, topic.as_str(), revision)?;
    let first = stack::position(db, revision, through)?;
    let end = stack::position(db, revision, base)?;
    let (Some(first), true) = (first, end.is_some() || whole) else {
        // Some of its commits are not known.
        all.add("")?;
        return Ok(Some(all));
    };
    let mut held: Vec<Holder> = Vec::new();
    let end = end.unwrap_or(u64::from(u32::MAX));
    let mut at = first;
    loop {
        let (from, next) = (at, at.saturating_add(TIPS).min(end));
        if from >= next {
            break;
        }
        let before = held.len();
        let mut add = |r: &Row<'_>| -> Result<u64, Failure> {
            let (position, generation) = (number(r, 0)?, number(r, 1)?);
            let mut known = held.iter_mut();
            match known.find(|h| h.position == position) {
                Some(h) if h.generation <= generation => {}
                Some(h) => (h.generation, h.topic) = (generation, stack::named(text(r, 2)?)?),
                None => {
                    let topic = stack::named(text(r, 2)?)?;
                    let new = Holder {
                        position,
                        generation,
                        topic,
                    };
                    td_alloc::push_in(admission, &mut held, new)
                        .map_err(|_| refs::Error::Allocation)?;
                }
            }
            Ok(position)
        };
        let range = [
            Arg::Value(Uint(revision)),
            Arg::Value(Uint(from)),
            Arg::Value(Uint(next)),
        ];
        db.query("held_first", &range, |r| add(&r).map(|_| ()))?;
        // Read to its end, whatever one page holds. Of a commit it has the
        // newest pushes only: with that many, an older one may be by anyone.
        let (mut last, mut of_last, mut cut) = (from, 0, false);
        db.query("tips_before", &range, |r| {
            let position = add(&r)?;
            of_last = if position == last { of_last + 1 } else { 1 };
            last = position;
            cut |= of_last >= OF_ONE;
            Ok(())
        })?;
        if cut {
            all.add("")?;
        }
        // The positions have no gap, and the last is below the 257th.
        if held.len() == before {
            break;
        }
        at = next;
    }
    let since = began(db, topic.as_str(), revision)?;
    held.retain(|h| h.topic.as_str() != topic.as_str() || h.generation <= since);
    held.sort_unstable_by(|a, b| {
        let key = |h: &Holder| (h.generation, h.position);
        key(a).cmp(&key(b))
    });
    held.dedup_by_key(|h| h.generation);
    for h in &held {
        all.pushed(db, h.topic.as_str(), h.generation)?;
    }
    Ok(Some(all))
}

/// Record who had a part in each current candidate that has nobody yet: a new
/// one, and those of a store from before this was known.
pub(in super::super) fn record(admission: &impl Reservations, path: &Path) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut tickets: Vec<[u8; 32]> = Vec::new();
        db.query("unauthored", &[], |r| {
            td_alloc::push_in(admission, &mut tickets, bytes(&r, 0)?)
                .map_err(|_| refs::Error::Allocation.into())
        })?;
        for ticket in &tickets {
            // What it reads is settled before the candidate was made.
            let Some(all) = db.snapshot(|db| authors(admission, db, ticket))? else {
                continue;
            };
            let mut names = [Text(""); MOST + 1];
            let mut count = 0;
            for (slot, name) in names.iter_mut().zip(all.names.iter().flatten()) {
                *slot = Text(name.as_str());
                count += 1;
            }
            // One without any is one of no agent.
            let names = names.get(..count.max(1)).ok_or_else(invalid)?;
            let args = [Arg::Value(Bytes(ticket)), Arg::Array(names)];
            apply(db, "record_authors", &args)?;
        }
        Ok(())
    })
}

/// A name and its family, if an operator gave it one.
struct Named {
    name: Author,
    family: Option<Family>,
}

/// All agents, or all reviewers, and those that only have a family so far.
fn named(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    role: &str,
) -> Result<Vec<Named>, Failure> {
    let mut all: Vec<Named> = Vec::new();
    let mut add = |name: &str, family| {
        let name = SmallText::copy(name).ok_or_else(invalid)?;
        td_alloc::push_in(admission, &mut all, Named { name, family })
            .map_err(|_| Failure::from(refs::Error::Allocation))
    };
    let mut after = Author::new();
    loop {
        let mut last = None;
        let args = [Arg::Value(Text(role)), Arg::Value(Text(after.as_str()))];
        db.query("families", &args, |r| {
            let name = text(&r, 0)?;
            last = Some(SmallText::copy(name).ok_or_else(invalid)?);
            add(name, Some(Family::read(&r, 1)?))
        })?;
        match last {
            Some(last) => after = last,
            None => break,
        }
    }
    let with = all.len();
    let (query, column) = match role {
        AGENT => ("agents", 0),
        _ => ("reviewers", 1),
    };
    db.query(query, &[], |r| {
        let name = text(&r, column)?;
        let known = all.iter().take(with).any(|n| n.name.as_str() == name);
        if !known {
            let name = SmallText::copy(name).ok_or_else(invalid)?;
            td_alloc::push_in(admission, &mut all, Named { name, family: None })
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    })?;
    all.sort_unstable_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    Ok(all)
}

/// `families`: whether a review must be of another family, and the family of
/// each agent and reviewer. An agent reads the same.
pub(in super::super) fn show(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (on, all) = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let all = [
                named(admission, db, AGENT)?,
                named(admission, db, REVIEWER)?,
            ];
            Ok((on(db)?, all))
        })
    })?;
    writeln!(out, "cross-review {}", if on { "on" } else { "off" })?;
    writeln!(out, "# role name family")?;
    for (role, names) in [AGENT, REVIEWER].iter().zip(&all) {
        for n in names {
            write!(out, "{role} {} ", n.name.as_str())?;
            match n.family {
                Some(family) => writeln!(out, "{family:?}")?,
                None => writeln!(out, "-")?,
            }
        }
    }
    Ok(out.flush()?)
}

/// `set-family agent|reviewer NAME FAMILY|-`.
pub(super) fn set(
    path: &Path,
    [role, name, family]: [&str; 3],
    mut out: impl Write,
) -> Result<(), Failure> {
    check_name(name)?;
    if ![AGENT, REVIEWER].contains(&role) {
        return Err(Failure::Usage);
    }
    let family = match family {
        "-" => None,
        word => Some(Family::parse(word).ok_or(Failure::Usage)?),
    };
    let known = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let (role_of, name_of) = (Arg::Value(Text(role)), Arg::Value(Text(name)));
        match &family {
            None => apply(db, "unset_family", &[role_of, name_of])?,
            Some(family) => apply(
                db,
                "set_family",
                &[
                    role_of,
                    name_of,
                    Arg::Value(Text(family.0.as_str())),
                    Arg::Value(Text(overrides::CLI_ACTOR)),
                    Arg::Value(Uint(checks::timestamp_ms())),
                ],
            )?,
        }
        let mut known = false;
        match role {
            AGENT => db.query("agent", &[name_of], |_| {
                known = true;
                Ok(())
            })?,
            _ => db.query("reviewers", &[], |r| {
                known |= text(&r, 1)? == name;
                Ok(())
            })?,
        }
        Ok(known)
    })?;
    if !known && family.is_some() {
        // A reviewer's first question may still come.
        writeln!(out, "the forge has not heard of {role} {name} yet")
            .and_then(|()| out.flush())
            .map_err(Failure::Committed)?;
    }
    Ok(())
}

/// What the rule keeps waiting as things stand, a line each.
pub(super) fn warn(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let (agents, reviewers, open) = db.snapshot(|db| {
        let agents = named(admission, db, AGENT)?;
        let mut open = Vec::new();
        db.query("open_authors", &[], |r| {
            let name = text(&r, 0)?;
            if let Some(at) = agents.iter().position(|n| n.name.as_str() == name) {
                if !open.contains(&at) {
                    td_alloc::push_in(admission, &mut open, at)
                        .map_err(|_| refs::Error::Allocation)?;
                }
            }
            Ok(())
        })?;
        Ok((agents, named(admission, db, REVIEWER)?, open))
    })?;
    let of = |family: &Family| {
        reviewers
            .iter()
            .any(|r| r.family.is_some_and(|f| f != *family))
    };
    let mut told: Vec<Family> = Vec::new();
    for agent in open.iter().filter_map(|at| agents.get(*at)) {
        let Some(family) = agent.family else {
            writeln!(
                out,
                "agent {} has no family: its open PRs need reviews by two model families",
                agent.name.as_str()
            )?;
            continue;
        };
        if !of(&family) && !told.contains(&family) {
            td_alloc::push_in(admission, &mut told, family).map_err(|_| refs::Error::Allocation)?;
            writeln!(
                out,
                "no reviewer has another family than {family:?}: open PRs by its agents wait"
            )?;
        }
    }
    for reviewer in reviewers.iter().filter(|r| r.family.is_none()) {
        writeln!(
            out,
            "reviewer {} has no family: its reviews allow nothing",
            reviewer.name.as_str()
        )?;
    }
    if !reviewers.iter().filter_map(|r| r.family).any(|f| of(&f)) {
        writeln!(
            out,
            "no two reviewers have different families: a PR whose authors are unknown or mixed waits"
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_family_is_one_plain_word() {
        for good in ["google", "openai", "x-1", &"a".repeat(32)] {
            assert!(Family::parse(good).is_some(), "{good}");
        }
        for bad in [
            "",
            "-",
            "-a",
            "Google",
            "a b",
            "a\n",
            "<b>",
            &"a".repeat(33),
        ] {
            assert!(Family::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_reviewer_is_offered_only_what_its_review_helps() {
        let [a, b] = ["google", "openai"].map(|f| Family::parse(f).unwrap());
        let takes = |own, lacks| [a, b].map(|f| Cross { own, lacks }.takes(f));
        // By one family: never its own, also once another has allowed it.
        assert_eq!(takes(Some(a), Some(Lacks::Other(a))), [false, true]);
        assert_eq!(takes(Some(a), None), [false, true]);
        // By unknown or several: each that is still missing.
        assert_eq!(takes(None, Some(Lacks::Two)), [true, true]);
        assert_eq!(takes(None, Some(Lacks::Other(a))), [false, true]);
        assert_eq!(takes(None, None), [true, true]);
        assert_eq!(takes(None, Some(Lacks::Authors)), [false, false]);
    }

    #[test]
    fn more_agents_than_are_recorded_count_as_unknown() {
        let mut all = Authors {
            names: [None; MOST + 1],
        };
        for n in 0..MOST + 3 {
            assert!(all.add(&format!("a{n}")).is_ok());
            assert!(all.add(&format!("a{n}")).is_ok());
        }
        let has = |name| {
            all.names
                .iter()
                .flatten()
                .any(|n: &Author| n.as_str() == name)
        };
        assert!(has("a0") && has("a15") && has("") && !has("a16"));
    }
}
