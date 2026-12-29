//! The owner's standing approval (DESIGN.md, "Standing approval"): land a
//! branch once its checks pass and an agent's review allows it, whatever
//! is pushed to it meanwhile.
use super::*;
mod agents;
mod compare;
mod line;
mod policy;
mod waits;
pub(super) use agents::{Judged, Waiting, ACTOR as BY_POLICY};
pub(super) use compare::{Contents, Delta, Fresh};
pub(super) use line::{again, awaited, front, hold, line, release, Place};
use opinion::wanted::Progress;
pub(super) use policy::{
    of_main as policy, rules_at, state as policy_at, Rules, State as Policy, Tip as MainTip,
    NAME as POLICY,
};
use std::time::{Duration, Instant};
use td_alloc::SmallText;
use td_git::pack::{Error, Revision};
pub(super) use waits::{Lack, PART};

/// One active standing approval.
pub(super) struct Consent {
    pub(super) id: [u8; 32],
    /// The candidate the owner approved.
    pub(super) ticket: [u8; 32],
    pub(super) topic: String,
    pub(super) actor: SmallText<64>,
    pub(super) at_ms: u64,
    change: [u8; 32],
    size: u64,
    /// Kept out of the line, by the owner or by what is `beyond`.
    pub(super) held: bool,
    /// By the owner.
    kept_out: bool,
    /// The current candidate has commits of another PR that the owner has not
    /// seen in it.
    pub(super) beyond: bool,
    /// The current candidate took commits over.
    foreign: bool,
    /// Those commits, where the forge knows them.
    pub(super) unseen: Vec<stack::Taken>,
    /// The candidate they saw last: the one approved, or released on.
    pub(super) seen: [u8; 32],
    front_ms: u64,
    /// The group whose failure this push may explain: its branches are
    /// checked in halves.
    pub(super) searched: Option<[u8; 32]>,
    /// The branch's current push.
    pub(super) revision: u64,
}

impl Consent {
    /// Read a row; one from before a store restore authorizes nothing.
    fn read(
        admission: &impl Reservations,
        r: &Row<'_>,
        epoch: &[u8; 16],
    ) -> Result<Option<Self>, Failure> {
        if bytes::<16>(r, 3)? != *epoch {
            return Ok(None);
        }
        let kept_out = stack::flag(r, 8)?;
        let beyond = stack::flag(r, 13)?;
        Ok(Some(Self {
            id: bytes(r, 0)?,
            ticket: bytes(r, 1)?,
            topic: td_alloc::string_in(admission, text(r, 2)?)
                .map_err(|_| refs::Error::Allocation)?,
            actor: SmallText::copy(text(r, 4)?).ok_or_else(invalid)?,
            at_ms: number(r, 5)?,
            change: bytes(r, 6)?,
            size: number(r, 7)?,
            held: kept_out || beyond,
            kept_out,
            beyond,
            foreign: stack::flag(r, 14)?,
            unseen: Vec::new(),
            seen: bytes(r, 12)?,
            // `compare` reads which.
            searched: stack::flag(r, 11)?.then_some([0; 32]),
            front_ms: number(r, 9)?,
            revision: number(r, 10)?,
        }))
    }

    pub(super) fn fronted(&self) -> bool {
        self.front_ms != 0
    }

    /// Whether main's policy gave it, not the owner.
    pub(super) fn by_policy(&self) -> bool {
        self.actor.as_str() == BY_POLICY
    }
}

/// What ended an approval by the policy where the owner gave their own, and
/// where they held it. No person has a name with a space.
const BY_OWNERS: &str = "owner's approval";
const ON_HOLD: &str = "policy on hold";

/// Who an approval is by, or who ended it, as a sentence has it.
pub(super) fn person(actor: &str) -> &str {
    match actor {
        BY_POLICY => "the policy",
        BY_OWNERS => "the owner, who gave their own approval",
        ON_HOLD => "the policy, while it was on hold",
        actor => actor,
    }
}

impl Consent {
    /// Compare what the current candidate took over with what the owner saw,
    /// and name the group it is searched in.
    fn compare(&mut self, admission: &impl Reservations, db: &mut Db<'_>) -> Result<(), Failure> {
        if let Some(group) = &mut self.searched {
            let args = [Arg::Value(Bytes(&self.id)), Arg::Value(Uint(self.revision))];
            db.query("searched", &args, |r| {
                *group = bytes(&r, 0)?;
                Ok(())
            })?;
        }
        if !self.foreign {
            return Ok(());
        }
        if let Some(ticket) = opinion::prepared(db, &self.topic)? {
            self.unseen = stack::taken_over(admission, db, &ticket, Some(&self.seen))?;
            self.beyond |= !self.unseen.is_empty();
            self.held |= self.beyond;
        }
        Ok(())
    }
}

/// Every active standing approval: what the owner moved to the front, the
/// latest move first, then by the branch's current push.
fn all(admission: &impl Reservations, db: &mut Db<'_>) -> Result<Vec<Consent>, Failure> {
    let epoch = db.ready.store_epoch;
    let mut list = Vec::new();
    db.query("standing", &[], |r| {
        if let Some(consent) = Consent::read(admission, &r, &epoch)? {
            if list.len() == refs::MAX_BRANCHES {
                return Err(refs::Error::Limit.into());
            }
            td_alloc::push_in(admission, &mut list, consent)
                .map_err(|_| refs::Error::Allocation)?;
        }
        Ok(())
    })?;
    for consent in &mut list {
        consent.compare(admission, db)?;
    }
    list.sort_unstable_by_key(|c| (std::cmp::Reverse(c.front_ms), c.revision));
    Ok(list)
}

/// How many other branches the owner approved and does not hold.
pub(super) fn others(db: &mut Db<'_>, topic: &str) -> Result<u64, Failure> {
    let epoch = db.ready.store_epoch;
    let mut count = 0;
    db.query("standing", &[], |r| {
        let held = stack::flag(&r, 8)? || stack::flag(&r, 13)?;
        let stands = !held && bytes::<16>(&r, 3)? == epoch;
        count += u64::from(stands && text(&r, 2)? != topic);
        Ok(())
    })?;
    Ok(count)
}

/// A branch's standing approval as it bears on its current candidate.
pub(super) struct Mark {
    pub(super) consent: Consent,
    /// The candidate, once prepared, and its state.
    pub(super) ticket: Option<[u8; 32]>,
    pub(super) state: &'static str,
    /// A check of its own was given up.
    pub(super) given_up: bool,
    /// The candidate is the very one approved.
    pub(super) same: bool,
    /// The candidate of the PR below that it is on.
    pub(super) below: Option<[u8; 32]>,
    /// The full check on the current main, while its other checks pass.
    pub(super) waits: Option<Main>,
    /// That check follows the result check, which has not passed.
    pub(super) later: bool,
    /// What agents' reviews say of the candidate.
    pub(super) gate: opinion::Gate,
    pub(super) review: Progress,
    /// Only the branch's first commits are selected, which no agent reviews.
    pub(super) part: bool,
    pub(super) place: Place,
    /// The open group it is in, once told.
    pub(super) group: Option<group::Together>,
    /// It could land but for this, once looked at.
    pub(super) lack: Option<Lack>,
}

/// The full check a candidate has not passed on the main it lands on,
/// under its own key.
pub(super) struct Main {
    pub(super) revision: u64,
    pub(super) key: [u8; 32],
    pub(super) check: Check,
}

impl Main {
    pub(super) fn failed(&self) -> bool {
        self.check.failed()
    }
}

/// That check of a candidate whose required checks pass, if it needs one.
pub(super) fn on_main(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    checks: &Checks,
) -> Result<Option<Main>, Failure> {
    Ok(match exact(db, ticket, &checks.full)? {
        Exact::Met(_) => None,
        Exact::Waits(main) => Some(main),
    })
}

impl Mark {
    fn new(
        db: &mut Db<'_>,
        consent: Consent,
        ticket: &[u8; 32],
        (checks, state): (&Checks, &'static str),
        gate: opinion::Gate,
        review: Progress,
        overtaken: bool,
    ) -> Result<Self, Failure> {
        let mut mark = Self {
            ticket: Some(*ticket),
            state,
            given_up: checks.given_up(),
            same: *ticket == consent.ticket,
            gate,
            review,
            ..Self::unprepared(consent)
        };
        if mark.pending() && overtaken {
            mark.state = "stale";
        }
        if mark.state == "pass" {
            mark.waits = on_main(db, ticket, checks)?;
        }
        mark.later = mark.state == "await-record" && on_main(db, ticket, checks)?.is_some();
        Ok(mark)
    }

    fn load(
        db: &mut Db<'_>,
        consent: Consent,
        ticket: &[u8; 32],
        gate: opinion::Gate,
    ) -> Result<Self, Failure> {
        let (checks, state) = read_status(db, ticket)?;
        let review = opinion::wanted::progress(db, consent.revision, gate)?;
        let overtaken = stack::overtaken(db, ticket)?;
        let below = match state {
            "stacked" => stack::lease(db, ticket)?.below(),
            _ => None,
        };
        let mark = Self::new(
            db,
            consent,
            ticket,
            (&checks, state),
            gate,
            review,
            overtaken,
        )?;
        Ok(Self { below, ..mark })
    }

    fn unprepared(consent: Consent) -> Self {
        Self {
            consent,
            ticket: None,
            state: "unprepared",
            given_up: false,
            same: false,
            below: None,
            waits: None,
            later: false,
            gate: opinion::Gate::default(),
            review: Progress::None,
            part: false,
            place: Place::Out,
            group: None,
            lack: None,
        }
    }
}

/// The pause and every standing approval on the queue's branches, each on
/// the branch's listed candidate.
pub(super) fn marks(
    admission: &impl Reservations,
    path: &Path,
    items: &[queue::Item],
) -> Result<(Pause, Vec<Mark>), Failure> {
    let short = |_| Failure::Refs(refs::Error::Allocation);
    let root = directory(path)?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let consents = all(admission, db)?;
            let mut list = Vec::new();
            for consent in consents {
                let item = items.iter().find(|i| i.name == consent.topic);
                let gate = item.map(|i| i.gate).unwrap_or_default();
                let mark = match item.and_then(|i| i.prepared.as_ref()) {
                    Some(p) => {
                        let review = item.map(|i| i.review).unwrap_or_default();
                        let status = (&p.checks, p.state);
                        let over = item.is_some_and(|i| i.overtaken(items));
                        Mark {
                            part: item.is_some_and(|i| i.tip != p.through),
                            below: p.below,
                            ..Mark::new(db, consent, &p.ticket, status, gate, review, over)?
                        }
                    }
                    None => Mark {
                        gate,
                        ..Mark::unprepared(consent)
                    },
                };
                td_alloc::push_in(admission, &mut list, mark).map_err(short)?;
            }
            line::order(&mut list);
            if !list.is_empty() {
                group::tell(admission, db, &mut list)?;
            }
            for mark in &mut list {
                mark.see_room(&root)?;
            }
            Ok((pause(db)?, list))
        })
    })
}

/// A candidate's branch.
pub(super) fn topic(path: &Path, ticket: &[u8; 32]) -> Result<Option<SmallText<211>>, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut topic = None;
        db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
            topic = SmallText::copy(text(&r, 0)?);
            Ok(())
        })?;
        Ok(topic)
    })
}

/// A candidate's branch and its standing approval, if it has one.
pub(super) fn mark_of(
    admission: &impl Reservations,
    path: &Path,
    ticket: &[u8; 32],
) -> Result<Option<(String, Mark)>, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let mut topic = None;
            db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
                topic = Some(
                    td_alloc::string_in(admission, text(&r, 0)?)
                        .map_err(|_| refs::Error::Allocation)?,
                );
                Ok(())
            })?;
            let topic = topic.ok_or(Failure::MissingCandidate)?;
            let gate = opinion::gate(db, ticket)?;
            Ok(mark(admission, db, &topic, ticket, gate)?.map(|mark| (topic, mark)))
        })
    })
}

/// The branch's standing approval on one candidate. Its place takes a look
/// at every other branch, so it is left out.
pub(super) fn mark(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    topic: &str,
    ticket: &[u8; 32],
    gate: opinion::Gate,
) -> Result<Option<Mark>, Failure> {
    match of_branch(admission, db, topic)? {
        Some(consent) => Mark::load(db, consent, ticket, gate).map(Some),
        None => Ok(None),
    }
}

/// The branch's standing approval, whether or not its current push is
/// prepared.
pub(super) fn of_branch(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    topic: &str,
) -> Result<Option<Consent>, Failure> {
    let epoch = db.ready.store_epoch;
    let mut found = None;
    db.query("standing_for", &[Arg::Value(Text(topic))], |r| {
        found = Consent::read(admission, &r, &epoch)?;
        Ok(())
    })?;
    if let Some(consent) = &mut found {
        consent.compare(admission, db)?;
    }
    Ok(found)
}

/// The standing approval under which a candidate landed by itself.
pub(super) struct Landed<'a> {
    pub(super) actor: &'a str,
    pub(super) approved_ms: u64,
    pub(super) ticket: [u8; 32],
    pub(super) landed_ms: u64,
}

pub(super) fn landed(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    mut visit: impl FnMut(Landed<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("automatic_landing", &[Arg::Value(Bytes(ticket))], |r| {
        visit(Landed {
            actor: text(&r, 0)?,
            approved_ms: number(&r, 1)?,
            ticket: bytes(&r, 2)?,
            landed_ms: number(&r, 3)?,
        })
    })
}

/// Whether automatic landing is paused, by whom and since when. The
/// version, 0 before the first change, binds the next one.
#[derive(Default)]
pub(super) struct Pause {
    pub(super) version: u64,
    pub(super) paused: bool,
    pub(super) actor: SmallText<64>,
    pub(super) at_ms: u64,
}

pub(super) fn pause(db: &mut Db<'_>) -> Result<Pause, Failure> {
    let mut state = Pause::default();
    db.query("landing_pause", &[], |r| {
        let Some(Value::Bool(paused)) = r.get(1) else {
            return Err(invalid().into());
        };
        state = Pause {
            version: number(&r, 0)?,
            paused,
            actor: SmallText::copy(text(&r, 2)?).ok_or_else(invalid)?,
            at_ms: number(&r, 3)?,
        };
        Ok(())
    })?;
    Ok(state)
}

fn set_pause(db: &mut Db<'_>, previous: u64, paused: bool, actor: &str) -> Result<(), Failure> {
    apply(
        db,
        "set_landing_pause",
        &[
            Arg::Value(Uint(previous)),
            Arg::Value(Value::Bool(paused)),
            Arg::Value(Text(actor)),
            Arg::Value(Uint(checks::timestamp_ms())),
        ],
    )
}

/// Stop automatic landing, whatever changed it meanwhile. Pausing twice
/// is no error.
pub(super) fn pause_landing(path: &Path, actor: &str) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        for _ in 0..32 {
            let now = pause(db)?;
            if now.paused {
                return Ok(());
            }
            match set_pause(db, now.version, true, actor) {
                Err(Failure::Refs(refs::Error::Stale)) => {}
                result => return result,
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })
}

/// End the pause of this version, or whichever stands.
pub(super) fn resume_landing(
    path: &Path,
    version: Option<u64>,
    actor: &str,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let version = match version {
            Some(version) => version,
            None => pause(db)?.version,
        };
        set_pause(db, version, false, actor)
    })
}

pub(super) fn cancel(path: &Path, id: &[u8; 32], actor: &str) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        apply(
            db,
            "cancel_consent",
            &[
                Arg::Value(Bytes(id)),
                Arg::Value(Text(actor)),
                Arg::Value(Uint(checks::timestamp_ms())),
            ],
        )
    })
}

/// Contents by ID: the approval's own record first, since a rewritten
/// branch no longer reaches what it replaced, then the pinned closures.
struct Closures<'r, 't, 'o, 'c, A> {
    format: Format,
    approved: Option<&'r compare::Approved<'c>>,
    admission: &'r A,
    topic: &'r mut Reader<'t, A>,
    onto: &'r mut Reader<'o, A>,
}

impl<A: Reservations> compare::Contents for Closures<'_, '_, '_, '_, A> {
    fn read(&mut self, id: &str) -> Result<Option<Vec<u8>>, Failure> {
        if let Some(kept) = self.approved.and_then(|a| a.text(id)) {
            return Ok(Some(
                td_alloc::copy_vec(self.admission, kept).map_err(Error::from)?,
            ));
        }
        let id = Id::from_hex(self.format, id).ok_or_else(invalid)?;
        let data = match self.topic.read_blob(id) {
            Err(Error::Missing) => self.onto.read_blob(id),
            other => other,
        };
        match data {
            Ok(data) => Ok(Some(data)),
            Err(Error::Missing | Error::Limit | Error::Exceeds(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// Why an approval ended, by the store's word for it; none is in force.
/// `current` says that the store was not restored since.
pub(super) fn ended(word: &str, current: bool) -> Result<Option<&'static str>, Failure> {
    Ok(Some(match word {
        "canceled" => "Canceled",
        "replaced" => "Replaced by a later approval",
        "decision" => "Ended by a later decision",
        "landed" => "Ended by a landing",
        "removed" => "Ended when the branch was removed or replaced",
        "main-set" => "Ended when the branch became main",
        "waits" => "Ended when reviews of two pushes in a row had asked for a fix",
        "-" if !current => "Ended by a restore",
        "-" => return Ok(None),
        _ => return Err(invalid().into()),
    }))
}

/// Whether a landing of the branch ended this approval, given on `ticket`.
pub(super) fn ended_by_landing(
    path: &Path,
    id: &[u8; 32],
    ticket: &[u8; 32],
) -> Result<bool, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let mut landed = false;
        db.query("consents_on", &[Arg::Value(Bytes(ticket))], |r| {
            landed |= bytes::<32>(&r, 6)? == *id && text(&r, 2)? == "landed";
            Ok(())
        })?;
        Ok(landed)
    })
}

/// The candidate's raw changes against its main, combined and then by
/// commit, replayed and checked against the ticket's result, and the
/// commits themselves.
fn changes<A: Reservations>(
    ticket: &Ticket,
    topic: &mut Reader<'_, A>,
    onto: &mut Reader<'_, A>,
) -> Result<(Vec<u8>, Vec<Revision>), Failure> {
    let who = td_git::object::Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let (mut commits, mut raw) = (Vec::new(), Vec::new());
    topic.landing_review(onto, ticket.through, who, None, &mut commits, &mut raw)?;
    if commits.last().map(|c| c.id) != Some(ticket.result) {
        return Err(Failure::CandidateMismatch);
    }
    Ok((raw, commits))
}

fn bodies(commits: &[Revision]) -> impl Iterator<Item = &[u8]> {
    commits.iter().map(|c| c.body.as_slice())
}

fn source_base(db: &mut Db<'_>, format: Format, ticket: &[u8; 32]) -> Result<Id, Failure> {
    let mut base = None;
    db.query("source_base", &[Arg::Value(Bytes(ticket))], |r| {
        base = Id::from_hex(format, text(&r, 0)?);
        Ok(())
    })?;
    Ok(base.ok_or_else(invalid)?)
}

/// Why a branch takes no approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refused {
    Landed,
    Deleted,
    /// Its candidate is approved or overridden: the owner lands that.
    Decided,
    /// The owner closed this push: changes requested, deferred or rejected.
    Closed,
}

impl Refused {
    pub(super) fn why(self) -> &'static str {
        match self {
            Self::Landed => "This PR's branch has landed, so there is nothing left to approve.",
            Self::Deleted => "This PR's branch was deleted or replaced, so there is nothing left to approve.",
            Self::Decided => "This PR or its exception is already approved. Land it from its page.",
            Self::Closed => "This PR is closed until its next push: changes were requested, or it was deferred or rejected.",
        }
    }
}

/// The candidate an approval names, checked with its result's form.
pub(super) fn seen(ticket: &str, result: &str) -> Result<[u8; 32], Failure> {
    if Id::from_hex(Format::Sha1, result).is_none()
        && Id::from_hex(Format::Sha256, result).is_none()
    {
        return Err(Failure::Usage);
    }
    checks::digest(ticket)
}

/// The branch an approval is given to.
pub(super) struct Approved {
    pub(super) topic: String,
    /// The candidate the approval names.
    ticket: [u8; 32],
    /// Its current candidate, whose page the owner can open.
    pub(super) page: Option<[u8; 32]>,
    /// That candidate's place among the push's, 0 before the first.
    prepared: u64,
    /// It has an approval that stands.
    pub(super) stands: bool,
    /// The policy's, which one by the owner takes the place of.
    policy: Option<[u8; 32]>,
}

/// Which commits a candidate selects: after the first, up to the second.
fn selection(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<(Id, Id), Failure> {
    let id = |hex: &str| Id::from_hex(Format::Sha1, hex).or(Id::from_hex(Format::Sha256, hex));
    let (mut base, mut through) = (None, None);
    let args = [Arg::Value(Bytes(ticket))];
    db.query("source_base", &args, |r| {
        base = id(text(&r, 0)?);
        Ok(())
    })?;
    db.query("ticket", &args, |r| {
        through = id(text(&r, 2)?);
        Ok(())
    })?;
    Ok((base.ok_or_else(invalid)?, through.ok_or_else(invalid)?))
}

/// The branch of a candidate the owner saw, whatever was pushed since. One
/// made anew after its end, or replaced by an operator, is another one.
fn target(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    seen: &[u8; 32],
    result: &str,
    actor: &str,
) -> Result<Result<Approved, Refused>, Failure> {
    let epoch = db.ready.store_epoch;
    let args = [Arg::Value(Bytes(seen)), Arg::Value(Bytes(&epoch))];
    let mut found = None;
    db.query("approvable", &args, |r| {
        let flag = |n| match r.get(n) {
            Some(Value::Bool(flag)) => Ok(flag),
            _ => Err(Failure::from(invalid())),
        };
        if text(&r, 1)? != result {
            return Err(Failure::CandidateMismatch);
        }
        if !flag(3)? {
            return Err(refs::Error::Stale.into());
        }
        let topic =
            td_alloc::string_in(admission, text(&r, 0)?).map_err(|_| refs::Error::Allocation)?;
        found = Some((topic, number(&r, 2)?, flag(4)?, flag(5)?));
        Ok(())
    })?;
    let (topic, revision, lives, open) = found.ok_or(Failure::MissingCandidate)?;
    // Whatever prepared a draft before drafts had no PR.
    if is_draft(&topic) {
        return Err(refs::Error::Stale.into());
    }
    if !lives {
        let mut landed = false;
        let args = [Arg::Value(Text(&topic)), Arg::Value(Uint(revision))];
        db.query("branch_end", &args, |r| {
            landed = r.get(0) == Some(Value::Bool(true));
            Ok(())
        })?;
        return Ok(Err(if landed {
            Refused::Landed
        } else {
            Refused::Deleted
        }));
    }
    if !open {
        return Ok(Err(Refused::Closed));
    }
    let (mut ticket, mut page, mut sequence, mut same) = (*seen, None, 0, false);
    db.query("prepared_ticket", &[Arg::Value(Text(&topic))], |r| {
        page = Some(bytes::<32>(&r, 0)?);
        same = number(&r, 1)? == revision;
        sequence = number(&r, 2)?;
        Ok(())
    })?;
    if let Some(current) = page {
        // The same commits, perhaps on a newer main.
        if same && selection(db, &current)? == selection(db, seen)? {
            ticket = current;
        }
        match read_status(db, &current)?.1 {
            "approved" | "overridden" => return Ok(Err(Refused::Decided)),
            "stale" | "landed" => page = None,
            _ => (),
        }
    }
    let (mut stands, mut policy) = (false, None);
    db.query("standing_for", &[Arg::Value(Text(&topic))], |r| {
        if let Some(consent) = Consent::read(admission, &r, &epoch)? {
            stands = actor == BY_POLICY || !consent.by_policy();
            policy = Some(consent.id).filter(|_| !stands);
        }
        Ok(())
    })?;
    Ok(Ok(Approved {
        topic,
        ticket,
        page,
        prepared: sequence,
        stands,
        policy,
    }))
}

/// What the owner approves, kept for the page that shows what changed
/// since. It holds nothing where the candidate is no longer current or is
/// too large to keep.
fn kept(admission: &impl Reservations, path: &Path, token: &[u8; 32]) -> Result<Vec<u8>, Failure> {
    let record = Ticket::view(admission, path, token, |_, _, _| Ok(())).and_then(
        |(ticket, selected, ())| {
            ticket.pair(selected)?.inspect(admission, |topic, onto| {
                let (raw, commits) = changes(&ticket, topic, onto)?;
                let mut contents = Closures {
                    format: ticket.format,
                    approved: None,
                    admission,
                    topic,
                    onto,
                };
                compare::record(admission, &raw, || bodies(&commits), &mut contents)
            })
        },
    );
    match record {
        Err(
            Failure::Refs(refs::Error::Stale)
            | Failure::StaleTip
            | Failure::MissingBranch
            | Failure::Pack(Error::Limit | Error::Exceeds(_)),
        ) => Ok(td_alloc::copy_vec(admission, compare::NOTHING).map_err(Error::from)?),
        record => record,
    }
}

/// Give an approval on what `read` found, with the generation it was read
/// at. Where `write` finds that a change of a ref or another decision came
/// first, what stands now says whether it is still to be given.
fn settle<D>(
    db: &mut D,
    mut read: impl FnMut(&mut D) -> Result<(Result<Approved, Refused>, u64), Failure>,
    mut write: impl FnMut(&mut D, &Approved, u64) -> Result<bool, Failure>,
) -> Result<Result<Approved, Refused>, Failure> {
    for _ in 0..32 {
        let (target, previous) = read(db)?;
        let target = match target {
            Ok(target) if !target.stands => target,
            settled => return Ok(settled),
        };
        match write(db, &target, previous) {
            Ok(true) => return Ok(Ok(target)),
            Ok(false) | Err(Failure::Refs(refs::Error::Stale)) => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::WouldBlock).into())
}

/// Approve the branch of a candidate the owner saw, once and for all. An
/// approval that stands is left as it is, with its place in the line, but
/// for one by the policy, which ends sooner than the owner's. `still` fails
/// where what the approval rests on is no longer so; no ref moves and no
/// candidate is made between that look and the approval.
pub(super) fn create(
    admission: &impl Reservations,
    path: &Path,
    seen: &[u8; 32],
    result: &str,
    actor: &str,
    still: impl Fn(&mut Db<'_>) -> Result<(), Failure>,
) -> Result<Result<Approved, Refused>, Failure> {
    let first = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| target(admission, db, seen, result, actor))
    })?;
    let ticket = match first {
        Err(refused) => return Ok(Err(refused)),
        Ok(target) if target.stands => return Ok(Ok(target)),
        Ok(target) => target.ticket,
    };
    // Nobody saw what the policy approves, so there is nothing to compare.
    let record = match actor {
        BY_POLICY => td_alloc::copy_vec(admission, compare::NOTHING).map_err(Error::from)?,
        _ => kept(admission, path, &ticket)?,
    };
    let mut id = [0u8; 32];
    td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("approval ID"))?;
    let at_ms = checks::timestamp_ms();
    connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let digest = reports::retain(admission, objects.external(), &record)?;
        let epoch = db.ready.store_epoch;
        let guard = db.statement("guard_generation")?;
        let cancel = db.statement("cancel_consent")?;
        let stand = db.statement("stand")?;
        let read = |db: &mut Db<'_>| {
            db.snapshot(|db| {
                still(db)?;
                let target = target(admission, db, seen, result, actor)?;
                Ok((target, current(db)?.1))
            })
        };
        settle(db, read, |db, target, previous| {
            let guard = CallIn {
                statement: guard,
                args: &[Arg::Value(Uint(previous))],
            };
            let page = target.page.unwrap_or_default();
            let args = [
                Arg::Value(Bytes(&id)),
                Arg::Value(Bytes(&ticket)),
                Arg::Value(Text(&target.topic)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Text(actor)),
                Arg::Value(Uint(at_ms)),
                Arg::Value(Bytes(&digest)),
                Arg::Value(Uint(record.len() as u64)),
                Arg::Value(Uint(target.prepared)),
                Arg::Value(Bytes(&page)),
            ];
            let stand = CallIn {
                statement: stand,
                args: &args,
            };
            let Some(policy) = &target.policy else {
                return db.txn(&[guard, stand]);
            };
            // The owner did not cancel it: that would keep the policy away.
            let ended = [
                Arg::Value(Bytes(policy)),
                Arg::Value(Text(BY_OWNERS)),
                Arg::Value(Uint(at_ms)),
            ];
            let cancel = CallIn {
                statement: cancel,
                args: &ended,
            };
            db.txn(&[guard, cancel, stand])
        })
    })
}

/// What a candidate holds beyond the approved change.
pub(super) enum Beyond<'r, 'c> {
    /// The approved commits themselves, perhaps on a newer main.
    Nothing,
    /// The approval kept nothing to compare with.
    Unknown,
    /// Main changed this file as well or, with no path, was rewound.
    Moved(Option<&'c [u8]>),
    /// It was approved on a version of a PR below that did not land, or
    /// landed as another commit.
    Below,
    Files {
        deltas: &'r [Delta<'c>],
        /// The commits that are not approved ones replayed.
        fresh: &'r [Fresh<'c>],
        contents: &'r mut dyn Contents,
    },
}

/// Compare a current candidate with what the owner approved.
pub(super) fn beyond<T, A: Reservations>(
    admission: &A,
    path: &Path,
    consent: &Consent,
    token: &[u8; 32],
    visit: impl FnOnce(Beyond<'_, '_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let (ticket, selected, (same, against, was_main)) =
        Ticket::view(admission, path, token, |db, format, _| {
            let read = |db: &mut Db<'_>, ticket: &[u8; 32]| {
                let mut found = None;
                db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
                    let id = |n| Ok::<_, Failure>(Id::from_hex(format, text(&r, n)?));
                    found = Some((id(1)?, id(2)?, id(3)?));
                    Ok(())
                })?;
                let (tip, through, against) = found.ok_or_else(invalid)?;
                let base = source_base(db, format, ticket)?;
                Ok::<_, Failure>(((tip, through, base), against.ok_or_else(invalid)?))
            };
            let (approved, against) = read(db, &consent.ticket)?;
            // The same commits, perhaps replayed onto a newer main.
            let same = read(db, token)?.0 == approved;
            let lease = stack::lease(db, &consent.ticket)?;
            Ok((same, against, stack::was_main(db, &lease)?))
        })?;
    if same {
        return visit(Beyond::Nothing);
    }
    let objects = connect(|db| Ok(Objects::open(path, &db.ready.store_id, false)?))?;
    let format = ticket.format;
    ticket.pair(selected)?.inspect(admission, |topic, onto| {
        let (raw, commits) = changes(&ticket, topic, onto)?;
        let (combined, steps) = compare::series(admission, &raw, bodies(&commits))?;
        let size = usize::try_from(consent.size).map_err(|_| invalid())?;
        if size > compare::MAX_RECORD {
            return Err(invalid().into());
        }
        let record = reports::load(admission, objects.external(), &consent.change, size)?;
        if record == compare::NOTHING {
            return visit(Beyond::Unknown);
        }
        let approved = compare::Approved::parse(admission, &record)?;
        let mut moved = Vec::new();
        // Where the approved commits lie unchanged below new ones, the replay
        // itself says what they leave, merged by lines or not.
        let (deltas, fresh) = if let Some(new) = compare::on_top(&approved.steps, &steps) {
            compare::above(admission, new)?
        } else {
            // Main never got the result of a PR below that changed since, or
            // was rewound past the approval's base.
            if !onto.contains(against)? {
                return visit(if was_main {
                    Beyond::Moved(None)
                } else {
                    Beyond::Below
                });
            }
            onto.diff_paths(against, &mut moved)?;
            let moved = compare::records(admission, &moved)?;
            let candidate = compare::records(admission, combined)?;
            match compare::deltas(admission, &approved.changes, &moved, &candidate)? {
                Err(path) => return visit(Beyond::Moved(Some(path))),
                Ok(deltas) => (
                    deltas,
                    compare::unapproved(admission, &approved.steps, &steps)?,
                ),
            }
        };
        let mut contents = Closures {
            format,
            approved: Some(&approved),
            admission,
            topic,
            onto,
        };
        visit(Beyond::Files {
            deltas: &deltas,
            fresh: &fresh,
            contents: &mut contents,
        })
    })
}

/// Failures in a row to land one candidate, each followed by a longer wait.
/// Kept by the process that lands.
#[derive(Default)]
pub(super) struct Retries(Vec<Retry>);

struct Retry {
    consent: [u8; 32],
    ticket: [u8; 32],
    failed: u32,
    /// Those that were not for lack of room.
    own: u32,
    until: Instant,
}

impl Retries {
    const WAIT: Duration = Duration::from_secs(15);
    const LONGEST: Duration = Duration::from_secs(300);
    /// Failures after which a group's branches are checked by themselves.
    const GROUP: u32 = 3;

    pub(super) fn waits(&self, consent: &[u8; 32], ticket: &[u8; 32], now: Instant) -> bool {
        self.0
            .iter()
            .any(|r| r.consent == *consent && r.ticket == *ticket && now < r.until)
    }

    /// Count a failure. How many there were in a row.
    pub(super) fn failed(
        &mut self,
        admission: &impl Reservations,
        consent: &[u8; 32],
        ticket: &[u8; 32],
        now: Instant,
    ) -> u32 {
        self.count(admission, (consent, ticket), now, true).0
    }

    /// Count a failure to land. Whether a group no longer stands on it.
    fn landing(
        &mut self,
        admission: &impl Reservations,
        consent: &[u8; 32],
        ticket: &[u8; 32],
        now: Instant,
        failure: &Failure,
    ) -> bool {
        let own = !short(failure);
        self.count(admission, (consent, ticket), now, own).1 >= Self::GROUP && own
    }

    fn count(
        &mut self,
        admission: &impl Reservations,
        (consent, ticket): (&[u8; 32], &[u8; 32]),
        now: Instant,
        own: bool,
    ) -> (u32, u32) {
        // Only a branch's current candidate counts.
        self.0
            .retain(|r| r.consent != *consent || r.ticket == *ticket);
        let last = self.0.iter().find(|r| r.consent == *consent);
        let (failed, before) = last.map_or((0, 0), |r| (r.failed, r.own));
        let failed = failed.saturating_add(1);
        let own = before.saturating_add(u32::from(own));
        self.0.retain(|r| r.consent != *consent);
        let retry = Retry {
            consent: *consent,
            ticket: *ticket,
            failed,
            own,
            until: now + Self::WAIT.saturating_mul(failed).min(Self::LONGEST),
        };
        // Without memory to count it, the next pass tries again.
        let _ = td_alloc::push_in(admission, &mut self.0, retry);
        (failed, own)
    }
}

/// What a candidate's checks passed on. A reusable check may have run on
/// another main; an automatic landing needs every check on the very tree
/// and base it lands.
pub(super) enum Exact {
    Met(Proof),
    /// The full check still to pass on the candidate, under a key of its
    /// own so that the reusable result stays the owner's to use.
    Waits(Main),
}

/// The attempt that ran on the candidate, 0 if its key says so, and the
/// ticket it ran for. Under an open group the key is the group's.
#[derive(Clone, Copy)]
pub(super) struct Proof {
    pub(super) key: [u8; 32],
    attempt: u64,
    origin: [u8; 32],
}

impl Proof {
    pub(super) fn args(&self) -> [Arg<'_>; 3] {
        [
            Arg::Value(Bytes(&self.key)),
            Arg::Value(Uint(self.attempt)),
            Arg::Value(Bytes(&self.origin)),
        ]
    }
}

pub(super) fn exact(db: &mut Db<'_>, ticket: &[u8; 32], full: &Check) -> Result<Exact, Failure> {
    let mut found = None;
    db.query("exactness", &[Arg::Value(Bytes(ticket))], |r| {
        let Some(Value::Bool(fixed)) = r.get(4) else {
            return Err(invalid().into());
        };
        let mut hash = Sha256::new();
        hash.update(b"td-forge exact candidate v1\0");
        hash.update(&bytes::<32>(&r, 1)?);
        for column in [2, 3] {
            hash.update(text(&r, column)?.as_bytes());
            hash.update(b"\0");
        }
        found = Some((number(&r, 0)?, bytes::<32>(&r, 1)?, hash.finalize(), fixed));
        Ok(())
    })?;
    let (revision, context, key, fixed) = found.ok_or(Failure::MissingCandidate)?;
    if fixed {
        return Ok(Exact::Met(Proof {
            key: context,
            attempt: 0,
            origin: *ticket,
        }));
    }
    let ran = |db: &mut Db<'_>, key: &[u8; 32], attempt| {
        let mut origin = None;
        let args = [
            Arg::Value(Uint(revision)),
            Arg::Value(Bytes(key)),
            Arg::Value(Uint(attempt)),
            Arg::Value(Bytes(ticket)),
        ];
        db.query("ran_on", &args, |r| {
            if let Some(Value::Bool(true)) = r.get(1) {
                origin = Some(bytes(&r, 0)?);
            }
            Ok::<_, Failure>(())
        })?;
        Ok::<_, Failure>(origin.map(|origin| {
            Exact::Met(Proof {
                key: *key,
                attempt,
                origin,
            })
        }))
    };
    if full.state == "pass" {
        if let Some(met) = ran(db, &context, full.attempt)? {
            return Ok(met);
        }
    }
    let check = Check::read(db, revision, &key)?;
    if check.state == "pass" {
        if let Some(met) = ran(db, &key, check.attempt)? {
            return Ok(met);
        }
    }
    Ok(Exact::Waits(Main {
        revision,
        key,
        check,
    }))
}

/// A full check an approved branch still needs on the main it lands on.
pub(super) struct Wanted {
    pub(super) ticket: [u8; 32],
    pub(super) consent: [u8; 32],
    pub(super) key: [u8; 32],
    pub(super) check: Check,
}

/// Whether main's policy lets anything land by itself.
pub(super) fn allowed(admission: &impl Reservations, path: &Path) -> Result<bool, Failure> {
    Ok(policy(admission, path)? == Policy::Valid)
}

/// The checks automatic landing waits for: of approved branches whose
/// required checks passed, but not on this main.
pub(super) fn wanted(
    admission: &impl Reservations,
    line: Vec<Mark>,
) -> Result<Vec<Wanted>, Failure> {
    let mut list = Vec::new();
    if connect(pause)?.paused {
        return Ok(list);
    }
    for mark in line.into_iter().filter(Mark::may) {
        let (Some(ticket), Some(main)) = (mark.ticket, mark.waits) else {
            continue;
        };
        let want = Wanted {
            ticket,
            consent: mark.consent.id,
            key: main.key,
            check: main.check,
        };
        td_alloc::push_in(admission, &mut list, want).map_err(|_| refs::Error::Allocation)?;
    }
    Ok(list)
}

// The most running checks one pass ends; the next one ends the rest.
const RUNNING: usize = 64;

/// End the running checks on an exact candidate that no landing waits for
/// any more: main moved on, the approval ended or landing is paused. Each
/// frees its builder's slot, whose endpoint asks whether its job is open.
/// The check is handed out again if it is wanted again.
fn end_displaced(db: &mut Db<'_>) -> Result<(), Failure> {
    let mut jobs = [[0; 32]; RUNNING];
    let mut count = 0;
    db.snapshot(|db| {
        let paused = pause(db)?.paused;
        db.query("exact_running", &[], |r| {
            let Some(Value::Bool(wanted)) = r.get(1) else {
                return Err(invalid().into());
            };
            if paused || !wanted {
                if let Some(job) = jobs.get_mut(count) {
                    *job = bytes(&r, 0)?;
                    count += 1;
                }
            }
            Ok(())
        })
    })?;
    for job in jobs.iter().take(count) {
        match apply(db, "end_exact", &[Arg::Value(Bytes(job))]) {
            // It ended by itself meanwhile.
            Ok(()) | Err(Failure::Refs(refs::Error::Stale)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn report(topic: &str, step: &str, failure: &Failure) {
    let mut err = io::stderr().lock();
    let _ = write!(
        err,
        "td-forge: {step} {topic} under its standing approval: "
    );
    let _ = crate::report(failure, &mut err);
}

/// Whether a failure is the forge's lack of room, memory or disk. The same
/// candidate lands once there is some, so its group stays.
pub(super) fn short(failure: &Failure) -> bool {
    use io::ErrorKind::{OutOfMemory, QuotaExceeded, StorageFull};
    match failure {
        Failure::Pack(Error::Allocation | Error::Worker)
        | Failure::Refs(refs::Error::Allocation) => true,
        Failure::Io(e) => matches!(e.kind(), OutOfMemory | QuotaExceeded | StorageFull),
        e => e.is_full(),
    }
}

/// Whether a landing is tried again after a wait: not after a failure of
/// the connection, which the caller's loop handles, nor after the
/// candidate's displacement by a push, a decision or a landing meanwhile.
fn waits(failure: &Failure) -> bool {
    !matches!(
        failure,
        Failure::Unreached(_)
            | Failure::Database(_)
            | Failure::Uncertain(_)
            | Failure::Refs(refs::Error::Stale)
            | Failure::StaleTip
            | Failure::MissingBranch
            | Failure::CandidateMismatch
    )
}

/// One automatic landing pass: let main's policy give and end its approvals,
/// ask for the reviews that approved branches lack and, in the order of the
/// line, land at most one whose checks and review allow it; while a group is
/// open, none but its next branch. Main then moved, so the caller prepares
/// again before the next. Whether it landed one.
pub(super) fn pass(
    admission: &(impl Reservations + Sync),
    path: &Path,
    retries: &mut Retries,
    judged: &mut Judged,
    mut out: impl Write,
) -> Result<bool, Failure> {
    agents::approve(admission, path, judged, &mut out)?;
    order::make_way(admission, path)?;
    let line = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        end_displaced(db)?;
        let line = db.snapshot(|db| line(admission, db))?;
        opinion::wanted::needed(admission, db, &line)?;
        Ok(line)
    })?;
    let turn = group::turn(admission, path)?;
    if line.is_empty() || !allowed(admission, path)? {
        out.flush()?;
        return Ok(false);
    }
    for Mark { consent, .. } in &line {
        match one(admission, path, consent, &turn, (retries, judged), &mut out) {
            Ok(false) => {}
            Ok(true) => {
                out.flush()?;
                return Ok(true);
            }
            // Displaced by a push, a decision or a landing meanwhile.
            Err(
                Failure::Refs(refs::Error::Stale)
                | Failure::StaleTip
                | Failure::MissingBranch
                | Failure::CandidateMismatch,
            ) => writeln!(out, "moved {}", consent.topic)?,
            Err(e) => return Err(e),
        }
    }
    out.flush()?;
    Ok(false)
}

fn one(
    admission: &(impl Reservations + Sync),
    path: &Path,
    consent: &Consent,
    turn: &group::Turn,
    (retries, judged): (&mut Retries, &Judged),
    out: &mut impl Write,
) -> Result<bool, Failure> {
    let ready = connect(|db| {
        db.snapshot(|db| {
            let mut ticket = None;
            db.query(
                "prepared_ticket",
                &[Arg::Value(Text(&consent.topic))],
                |r| {
                    ticket = Some((bytes::<32>(&r, 0)?, number(&r, 1)?));
                    Ok(())
                },
            )?;
            // The branch may have been pushed since the approvals were read.
            let Some((ticket, revision)) = ticket else {
                return Ok(None);
            };
            let (checks, state) = read_status(db, &ticket)?;
            if stack::overtaken(db, &ticket)? {
                return Ok(None);
            }
            // An override or the owner's own approval is theirs to land.
            if matches!(
                state,
                "stale" | "stacked" | "landed" | "approved" | "overridden"
            ) {
                return Ok(None);
            }
            let gate = opinion::gate(db, &ticket)?;
            if consent.held || gate.holds() || pause(db)?.paused {
                return Ok(None);
            }
            // Another review was asked for, and may ask to wait.
            if line::awaited(opinion::wanted::progress(db, revision, gate)?) {
                return Ok(None);
            }
            let proof = match turn {
                group::Turn::None if state == "pass" => match exact(db, &ticket, &checks.full)? {
                    Exact::Met(proof) => Some(proof),
                    Exact::Waits(_) => None,
                },
                group::Turn::Land(next) if next.covers(db, consent, revision, &ticket)? => {
                    Some(Proof {
                        key: next.key,
                        attempt: 0,
                        origin: ticket,
                    })
                }
                _ => None,
            };
            // A push, or the owner's word, came after the policy approved it.
            if proof.is_some()
                && consent.by_policy()
                && !judged.stands(admission, db, &consent.topic, &ticket)?
            {
                return Ok(None);
            }
            Ok(proof.map(|proof| Ready {
                ticket,
                checks,
                proof,
                vouched: match turn {
                    group::Turn::Land(next) => Some(next.evidence),
                    _ => None,
                },
            }))
        })
    })?;
    let Some(ready) = ready else {
        return Ok(false);
    };
    let ticket = ready.ticket;
    if retries.waits(&consent.id, &ticket, Instant::now()) {
        return Ok(false);
    }
    // One of a group keeps back the rest.
    let noted = ready.vouched.map_or(ticket, |_| ready.proof.key);
    match attempt(admission, path, consent, &ready, out) {
        Err(e) if waits(&e) => {
            report(&consent.topic, "landing", &e);
            note(path, &consent.topic, &noted, lack(&e));
            let now = Instant::now();
            let failed = retries.landing(admission, &consent.id, &ticket, now, &e);
            if ready.vouched.is_some() && failed {
                group::close(path, &ready.proof.key, true)?;
            }
            Ok(false)
        }
        Ok(landed) => {
            note(path, &consent.topic, &noted, None);
            Ok(landed)
        }
        displaced => displaced,
    }
}

/// What the forge lacked for a landing, if the operator can tell and add it.
pub(super) fn lack(failure: &Failure) -> Option<Lack> {
    use io::ErrorKind::{QuotaExceeded, StorageFull};
    match failure {
        Failure::Io(e) if matches!(e.kind(), QuotaExceeded | StorageFull) => Some(Lack::Disk),
        e => e.is_full().then_some(Lack::Room),
    }
}

/// Leave for the pages what the last try lacked.
fn note(path: &Path, topic: &str, id: &[u8; 32], lack: Option<Lack>) {
    for kind in Lack::ALL {
        let done = match lack == Some(*kind) {
            true => kind.note().set(path, id),
            false => kind.note().clear(path, id),
        };
        if let Err(e) = done {
            report(topic, "noting what the forge lacks for", &e);
        }
    }
}

/// A prepared candidate that may land, as one snapshot shows it.
struct Ready {
    ticket: [u8; 32],
    checks: Checks,
    /// That the required checks passed on what would land.
    proof: Proof,
    /// The evidence of the group's pass, where that is the proof.
    vouched: Option<[u8; 32]>,
}

/// Land the candidate if main's policy lets anything land by itself.
fn attempt(
    admission: &(impl Reservations + Sync),
    path: &Path,
    consent: &Consent,
    ready: &Ready,
    out: &mut impl Write,
) -> Result<bool, Failure> {
    let Ready {
        ticket,
        checks,
        proof,
        vouched: vouched_by,
    } = ready;
    if !allowed(admission, path)? {
        return Ok(false);
    }
    let mut result = None;
    connect(|db| {
        db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
            result = Id::from_hex(Format::Sha1, text(&r, 4)?)
                .or(Id::from_hex(Format::Sha256, text(&r, 4)?));
            Ok(())
        })
    })?;
    let mut buf = [0; 64];
    let result = schedule::hex(&mut buf, result.ok_or_else(invalid)?)?;
    let bound = |check: &Check| {
        Ok::<_, Failure>(Pass {
            attempt: check.attempt,
            evidence: check.evidence.ok_or_else(invalid)?,
        })
    };
    let vouched = |after: u64, evidence| {
        Ok::<_, Failure>(Pass {
            attempt: after.checked_add(1).ok_or_else(invalid)?,
            evidence,
        })
    };
    let (full, record) = match (vouched_by, &checks.record) {
        (&Some(evidence), record) => (
            vouched(checks.full.attempt, evidence)?,
            match record {
                Some(check) => vouched(check.attempt, evidence)?,
                None => Pass::NONE,
            },
        ),
        (None, record) => (
            bound(&checks.full)?,
            match record {
                Some(check) => bound(check)?,
                None => Pass::NONE,
            },
        ),
    };
    let intent = land::Intent::Standing {
        consent: &consent.id,
        proof,
        grouped: vouched_by.is_some(),
        full,
        record,
    };
    land::run(admission, path, ticket, result, intent)?;
    writeln!(out, "landed {} {}", consent.topic, Id::Sha256(*ticket))?;
    Ok(true)
}

/// `standing-approvals REPO`: the switch, then each active approval with
/// what its branch waits for.
fn list(admission: &impl Reservations, path: &Path, mut out: impl Write) -> Result<(), Failure> {
    // Read before the list, so a branch that changes meanwhile gets no words.
    let look = match order::Look::new(admission, path) {
        Ok(look) => Some(look),
        // Without a policy for main nothing is approved.
        Err(Failure::Refs(refs::Error::Stale)) => None,
        // The approvals are in the database. The words also need every
        // branch's objects, and one that is damaged must not hide the rest.
        Err(e) => {
            let mut err = io::stderr().lock();
            let _ = write!(err, "td-forge: the list goes without its `waits` lines: ");
            let _ = crate::report(&e, &mut err);
            None
        }
    };
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let switch = pause(db)?;
            let state = if switch.paused { "paused" } else { "running" };
            if switch.version == 0 {
                writeln!(out, "{state} - 0")?;
            } else {
                writeln!(out, "{state} {} {}", switch.actor.as_str(), switch.at_ms)?;
            }
            let mut marks = line(admission, db)?;
            group::tell(admission, db, &mut marks)?;
            for mark in marks {
                let c = &mark.consent;
                write!(
                    out,
                    "{} {} {} {} {}",
                    Id::Sha256(c.id),
                    c.topic,
                    Id::Sha256(c.ticket),
                    c.actor.as_str(),
                    c.at_ms
                )?;
                match mark.ticket {
                    None => write!(out, " unprepared - - -")?,
                    Some(ticket) => {
                        let waits = mark.waits.as_ref();
                        let group = mark.group.as_ref();
                        let state = match waits {
                            _ if group.is_some() => "await-group",
                            Some(main) if main.failed() => "fail-main",
                            _ if mark.state != "pass" => mark.state,
                            _ if mark.gate.asks_fix() => "await-fix",
                            _ if mark.gate.awaits.holds() => "await-issue",
                            _ if mark.gate.missing() => "await-review",
                            Some(_) => "await-main",
                            None => mark.state,
                        };
                        write!(out, " {state} {}", Id::Sha256(ticket))?;
                        // What `job-log` and `retry-check` take.
                        let main = waits.filter(|_| matches!(state, "await-main" | "fail-main"));
                        let ids = match group {
                            Some(g) => [Some(g.key), g.check.job],
                            None => [main.map(|w| w.key), main.and_then(|w| w.check.job)],
                        };
                        for id in ids {
                            match id {
                                Some(id) => write!(out, " {}", Id::Sha256(id))?,
                                None => out.write_all(b" -")?,
                            }
                        }
                    }
                }
                writeln!(out, " {}", mark.place)?;
                for run in &c.unseen {
                    writeln!(out, "took {} {}", run.upto, run.from.as_str())?;
                }
                let same = |m: &&Mark| m.consent.id == c.id && m.ticket == mark.ticket;
                let told = look
                    .as_ref()
                    .and_then(|look| Some((look, look.marks.iter().find(same)?)));
                if let Some((look, mark)) = told {
                    own::words(look, mark, &mut out)?;
                }
            }
            Ok(())
        })
    })?;
    Ok(out.flush()?)
}

/// The operator's approval of a candidate's branch, and whether it stood
/// before.
pub(super) fn consent(
    admission: &impl Reservations,
    path: &Path,
    ticket: &[u8; 32],
    result: &str,
) -> Result<bool, Failure> {
    create(
        admission,
        path,
        ticket,
        result,
        overrides::CLI_ACTOR,
        |_| Ok(()),
    )?
    .map(|given| given.stands)
    .map_err(|refused| Failure::Review(refused.why()))
}

pub(super) const COMMANDS: &[&str] = &[
    "land-when-ready",
    "cancel-landing",
    "hold-landing",
    "release-landing",
    "front-landing",
    "standing-approvals",
    "pause-landing",
    "resume-landing",
    "land-ready",
    "landing-policy",
];

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    let rest = (args.next(), args.next(), args.next());
    match (command, &rest) {
        ("land-when-ready", (Some(ticket), Some(result), None)) => {
            let result = arg(result)?;
            let ticket = seen(arg(ticket)?, result)?;
            consent(admission, path, &ticket, result).map(|_| ())
        }
        ("cancel-landing", (Some(id), None, None)) => {
            cancel(path, &checks::digest(arg(id)?)?, overrides::CLI_ACTOR)
        }
        ("hold-landing", (Some(id), None, None)) => hold(path, &checks::digest(arg(id)?)?),
        ("release-landing", (Some(id), ticket, None)) => {
            let seen = ticket
                .as_ref()
                .map(|t| checks::digest(arg(t)?))
                .transpose()?;
            release(admission, path, &checks::digest(arg(id)?)?, seen.as_ref())
        }
        ("front-landing", (Some(id), None, None)) => front(path, &checks::digest(arg(id)?)?),
        ("pause-landing", (None, None, None)) => pause_landing(path, overrides::CLI_ACTOR),
        ("resume-landing", (None, None, None)) => resume_landing(path, None, overrides::CLI_ACTOR),
        ("standing-approvals", (None, None, None)) => list(admission, path, out),
        ("land-ready", (None, None, None)) => {
            let (mut retries, mut judged) = (Retries::default(), Judged::default());
            pass(admission, path, &mut retries, &mut judged, out).map(|_| ())
        }
        ("landing-policy", (None, None, None)) => policy::show(admission, path, out),
        _ => Err(Failure::Usage),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::repository::Room;
    use td_alloc::Alloc;
    use td_git::pack::Bound;

    #[test]
    fn a_failure_of_the_connection_or_a_push_is_not_the_candidate_s() {
        for failure in [
            Failure::from(Error::Checksum),
            Failure::MergeCommit,
            invalid().into(),
        ] {
            assert!(waits(&failure));
        }
        assert!(!waits(&refs::Error::Stale.into()));
        assert!(!waits(&Failure::Unreached(io::ErrorKind::NotFound.into())));
    }

    #[test]
    fn a_group_stays_while_the_forge_has_no_room() {
        let all = Alloc::UNLIMITED;
        let (a, t) = ([1; 32], [2; 32]);
        let now = Instant::now();
        let mut r = Retries::default();
        let full = Failure::Full(Room {
            bytes: 2,
            objects: 0,
            links: 0,
            allowed: 1,
            resident_pack: false,
        });
        for failure in [
            full,
            Error::Exceeds(Bound::Snapshot).into(),
            Error::Allocation.into(),
            io::Error::from(io::ErrorKind::StorageFull).into(),
        ] {
            // It is tried again, each time after longer, and does not end.
            assert!(waits(&failure));
            for _ in 0..9 {
                assert!(!r.landing(&all, &a, &t, now, &failure));
            }
        }
        assert!(r.waits(&a, &t, now + Duration::from_secs(299)));
        // Only failures that tell of the group count for its end.
        let missing = Failure::Pack(Error::Missing);
        assert!(!r.landing(&all, &a, &t, now, &missing));
        assert!(!r.landing(&all, &a, &t, now, &missing));
        assert!(!r.landing(&all, &a, &t, now, &Error::Allocation.into()));
        assert!(r.landing(&all, &a, &t, now, &missing));
    }

    #[test]
    fn a_click_that_lost_a_race_says_what_stands() {
        let found = |stands| {
            Ok(Approved {
                topic: String::new(),
                ticket: [0; 32],
                page: None,
                prepared: 0,
                stands,
                policy: None,
            })
        };
        // How each write ends, what each read finds and what is said.
        type Try = fn() -> Result<bool, Failure>;
        let (taken, moved): (Try, Try) = (|| Ok(true), || Ok(false));
        let lost: Try = || Err(refs::Error::Stale.into());
        type Said = Result<bool, Refused>;
        type Case<'a> = (&'a [Try], &'a [Said], Said);
        let cases: &[Case<'_>] = &[
            (&[taken], &[Ok(false)], Ok(false)),
            (&[], &[Ok(true)], Ok(true)),
            (&[moved, taken], &[Ok(false); 2], Ok(false)),
            (&[lost, taken], &[Ok(false); 2], Ok(false)),
            // Another click, and the owner's approval of the candidate.
            (&[lost], &[Ok(false), Ok(true)], Ok(true)),
            (
                &[lost],
                &[Ok(false), Err(Refused::Decided)],
                Err(Refused::Decided),
            ),
        ];
        for &(writes, reads, says) in cases {
            let mut left = (reads.iter(), writes.iter());
            let mut generation = 0;
            let said = settle(
                &mut left,
                |left| {
                    generation += 1;
                    let next = *left.0.next().unwrap();
                    Ok((next.and_then(found), generation))
                },
                |left, _, _| left.1.next().unwrap()(),
            );
            assert_eq!(said.ok().unwrap().map(|t| t.stands), says);
            assert!(left.0.next().is_none() && left.1.next().is_none());
        }
        // Any other failure is the caller's, and it does not try for ever.
        let read = |_: &mut ()| Ok((found(false), 1));
        let failed = settle(&mut (), read, |_, _, _| Err(Failure::MergeCommit));
        assert!(matches!(failed, Err(Failure::MergeCommit)));
        assert!(settle(&mut (), read, |_, _, _| Ok(false)).is_err());
    }

    #[test]
    fn failures_in_a_row_wait_longer_and_never_stop() {
        let (all, none) = (Alloc::UNLIMITED, Alloc::new(0));
        let mut r = Retries::default();
        let (a, b, t, u) = ([1; 32], [2; 32], [3; 32], [4; 32]);
        let start = Instant::now();
        let after = |s| start + Duration::from_secs(s);
        assert!(!r.waits(&a, &t, start));
        assert_eq!(r.failed(&all, &a, &t, start), 1);
        assert!(r.waits(&a, &t, after(14)) && !r.waits(&a, &t, after(15)));
        assert!(!r.waits(&b, &t, start) && !r.waits(&a, &u, start));
        assert_eq!(r.failed(&all, &a, &t, after(15)), 2);
        assert!(r.waits(&a, &t, after(44)) && !r.waits(&a, &t, after(45)));
        // Another approval counts alone, another candidate starts over.
        assert_eq!(r.failed(&all, &b, &t, start), 1);
        for n in 3..50 {
            assert_eq!(r.failed(&all, &a, &t, start), n);
        }
        assert!(r.waits(&a, &t, after(299)) && !r.waits(&a, &t, after(300)));
        assert_eq!(r.failed(&all, &a, &u, start), 1);
        assert_eq!(Retries::default().failed(&none, &a, &u, start), 1);
    }
}
