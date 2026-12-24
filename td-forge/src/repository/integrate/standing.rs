//! The owner's standing approval (DESIGN.md, "Standing approval"): land a
//! branch once its checks pass, if only minor changes followed the
//! candidate they approved.
use super::*;
mod line;
mod policy;
mod weigh;
pub(super) use line::{front, hold, line, Place};
use opinion::wanted::Progress;
pub(super) use policy::{state as policy_of, State as Policy, NAME as POLICY};
use std::time::{Duration, Instant};
use td_alloc::SmallText;
use td_git::pack::{Error, Revision};
pub(super) use weigh::{Basis, Contents, Delta, Fresh, Step, Verdict, Weight};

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
    pub(super) held: bool,
    front_ms: u64,
    /// The check of a group with this push failed: it is checked alone.
    pub(super) alone: bool,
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
        let (Some(Value::Bool(held)), Some(Value::Bool(alone))) = (r.get(8), r.get(11)) else {
            return Err(invalid().into());
        };
        Ok(Some(Self {
            id: bytes(r, 0)?,
            ticket: bytes(r, 1)?,
            topic: td_alloc::string_in(admission, text(r, 2)?)
                .map_err(|_| refs::Error::Allocation)?,
            actor: SmallText::copy(text(r, 4)?).ok_or_else(invalid)?,
            at_ms: number(r, 5)?,
            change: bytes(r, 6)?,
            size: number(r, 7)?,
            held,
            alone,
            front_ms: number(r, 9)?,
            revision: number(r, 10)?,
        }))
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
    list.sort_unstable_by_key(|c| (std::cmp::Reverse(c.front_ms), c.revision));
    Ok(list)
}

impl Weight {
    /// Read a verdict, its lines, its path and its basis from column `at` on.
    fn read(admission: &impl Reservations, r: &Row<'_>, at: usize) -> Result<Self, Failure> {
        let Some(Bytes(path)) = r.get(at + 2) else {
            return Err(invalid().into());
        };
        Ok(Self {
            verdict: Verdict::parse(text(r, at)?).ok_or_else(invalid)?,
            basis: Basis::parse(text(r, at + 3)?).ok_or_else(invalid)?,
            lines: number(r, at + 1)?,
            path: td_alloc::copy_vec(admission, path).map_err(|_| refs::Error::Allocation)?,
        })
    }
}

/// A branch's standing approval as it bears on its current candidate.
pub(super) struct Mark {
    pub(super) consent: Consent,
    /// The candidate, once prepared, and its state.
    pub(super) ticket: Option<[u8; 32]>,
    pub(super) state: &'static str,
    pub(super) weight: Option<Weight>,
    /// A check of its own was given up.
    pub(super) given_up: bool,
    /// The candidate is the very one approved.
    pub(super) same: bool,
    /// The full check on the current main, while its other checks pass.
    pub(super) waits: Option<Main>,
    /// What agents' reviews say of the candidate.
    pub(super) gate: opinion::Gate,
    review: Progress,
    pub(super) place: Place,
    /// The open group it is in, once told.
    pub(super) group: Option<group::Together>,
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
        weight: Option<Weight>,
        (checks, state): (&Checks, &'static str),
        gate: opinion::Gate,
        review: Progress,
    ) -> Result<Self, Failure> {
        let mut mark = Self {
            ticket: Some(*ticket),
            state,
            given_up: checks.given_up(),
            same: *ticket == consent.ticket,
            weight,
            gate,
            review,
            ..Self::unprepared(consent)
        };
        if state == "pass" && mark.minor() {
            mark.waits = on_main(db, ticket, checks)?;
        }
        Ok(mark)
    }

    fn load(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        consent: Consent,
        ticket: &[u8; 32],
        gate: opinion::Gate,
    ) -> Result<Self, Failure> {
        let weight = weight(admission, db, &consent.id, ticket)?;
        let (checks, state) = read_status(db, ticket)?;
        let review = opinion::wanted::progress(db, consent.revision, gate)?;
        Self::new(db, consent, ticket, weight, (&checks, state), gate, review)
    }

    fn unprepared(consent: Consent) -> Self {
        Self {
            consent,
            ticket: None,
            state: "unprepared",
            weight: None,
            given_up: false,
            same: false,
            waits: None,
            gate: opinion::Gate::default(),
            review: Progress::None,
            place: Place::Out,
            group: None,
        }
    }

    fn minor(&self) -> bool {
        self.weight.is_some() && !self.asks()
    }

    /// The candidate waits for the owner.
    pub(super) fn asks(&self) -> bool {
        self.weight
            .as_ref()
            .is_some_and(|w| w.verdict != Verdict::Minor)
    }
}

/// The pause and every standing approval on the queue's branches, each
/// weighed against the branch's listed candidate.
pub(super) fn marks(
    admission: &impl Reservations,
    path: &Path,
    items: &[queue::Item],
) -> Result<(Pause, Vec<Mark>), Failure> {
    let short = |_| Failure::Refs(refs::Error::Allocation);
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let consents = all(admission, db)?;
            let mut weights = Vec::new();
            if !consents.is_empty() {
                db.query("standing_weights", &[], |r| {
                    let (id, ticket) = (bytes::<32>(&r, 0)?, bytes::<32>(&r, 1)?);
                    let weight = Weight::read(admission, &r, 2)?;
                    td_alloc::push_in(admission, &mut weights, (id, ticket, weight)).map_err(short)
                })?;
            }
            let mut list = Vec::new();
            for consent in consents {
                let item = items.iter().find(|i| i.name == consent.topic);
                let gate = item.map(|i| i.gate).unwrap_or_default();
                let mark = match item.and_then(|i| i.prepared.as_ref()) {
                    Some(p) => {
                        // The queue was read before this snapshot.
                        let at = weights
                            .iter()
                            .position(|(id, ticket, _)| *id == consent.id && *ticket == p.ticket);
                        let weight = at.map(|at| weights.swap_remove(at).2);
                        let review = item.map(|i| i.review).unwrap_or_default();
                        let status = (&p.checks, p.state);
                        Mark::new(db, consent, &p.ticket, weight, status, gate, review)?
                    }
                    None => Mark {
                        gate,
                        ..Mark::unprepared(consent)
                    },
                };
                td_alloc::push_in(admission, &mut list, mark).map_err(short)?;
            }
            line::number(&mut list);
            if !list.is_empty() {
                group::tell(admission, db, &mut list)?;
            }
            Ok((pause(db)?, list))
        })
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
            let gate = opinion::gate(admission, db, ticket)?;
            Ok(mark(admission, db, &topic, ticket, gate)?.map(|mark| (topic, mark)))
        })
    })
}

/// The branch's standing approval, weighed against one candidate. Its
/// place takes a look at every other branch, so it is left out.
pub(super) fn mark(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    topic: &str,
    ticket: &[u8; 32],
    gate: opinion::Gate,
) -> Result<Option<Mark>, Failure> {
    let epoch = db.ready.store_epoch;
    let mut found = None;
    db.query("standing_for", &[Arg::Value(Text(topic))], |r| {
        found = Consent::read(admission, &r, &epoch)?;
        Ok(())
    })?;
    match found {
        Some(consent) => Mark::load(admission, db, consent, ticket, gate).map(Some),
        None => Ok(None),
    }
}

/// What the candidate was found to change beyond the approval, once
/// weighed.
pub(super) fn weight(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    consent: &[u8; 32],
    ticket: &[u8; 32],
) -> Result<Option<Weight>, Failure> {
    let mut found = None;
    let args = [Arg::Value(Bytes(consent)), Arg::Value(Bytes(ticket))];
    db.query("weighing", &args, |r| {
        found = Some(Weight::read(admission, &r, 0)?);
        Ok(())
    })?;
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
    approved: Option<&'r weigh::Approved<'c>>,
    admission: &'r A,
    topic: &'r mut Reader<'t, A>,
    onto: &'r mut Reader<'o, A>,
}

impl<A: Reservations> weigh::Contents for Closures<'_, '_, '_, '_, A> {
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

/// The paths where the approved commits may bring back what main had when
/// they were approved, and the approval so did not show: those main changed
/// both between `fork` and that base, `against`, and since, in `moved`. Every
/// path in `moved` if that takes too much to tell, or if the branch starts
/// after commits of its own that landed, which main has as others.
fn returning<'a, A: Reservations>(
    admission: &A,
    onto: &mut Reader<'_, A>,
    (fork, against): (Id, Id),
    moved: &[review::Change<'a>],
) -> Result<Vec<&'a [u8]>, Failure> {
    if fork == against || moved.is_empty() {
        return Ok(Vec::new());
    }
    let mut whole = Vec::new();
    match onto.diff_paths(fork, &mut whole) {
        Ok(()) => weigh::twice(admission, &weigh::records(admission, &whole)?, moved),
        Err(Error::Missing | Error::Limit) => {
            let mut all = Vec::new();
            for change in moved {
                td_alloc::push_in(admission, &mut all, change.path).map_err(Error::from)?;
            }
            Ok(all)
        }
        Err(e) => Err(e.into()),
    }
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

/// Record the owner's standing approval of one prepared candidate.
/// `verify` rechecks what they saw, in the snapshot whose generation the
/// transaction then requires.
pub(super) fn create(
    admission: &impl Reservations,
    path: &Path,
    token: &[u8; 32],
    result: &str,
    actor: &str,
    verify: impl Fn(&mut Db<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let (ticket, selected, ()) = Ticket::load(admission, path, token, |db, _, _, _, _| {
        if approved(db, token)?.is_some() || overrides::exists(db, token)? {
            return Err(refs::Error::Stale.into());
        }
        verify(db)
    })?;
    if Id::from_hex(ticket.format, result) != Some(ticket.result) {
        return Err(Failure::CandidateMismatch);
    }
    let record = ticket.pair(selected)?.inspect(admission, |topic, onto| {
        let (raw, commits) = changes(&ticket, topic, onto)?;
        let mut contents = Closures {
            format: ticket.format,
            approved: None,
            admission,
            topic,
            onto,
        };
        weigh::record(admission, &raw, || bodies(&commits), &mut contents)
    })?;
    let mut id = [0u8; 32];
    td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("approval ID"))?;
    let at_ms = checks::timestamp_ms();
    connect(|db| {
        if db.ready.store_id != ticket.ready.store_id
            || db.ready.store_epoch != ticket.ready.store_epoch
        {
            return Err(refs::Error::Stale.into());
        }
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let digest = reports::retain(admission, objects.external(), &record)?;
        let epoch = db.ready.store_epoch;
        let guard = db.statement("guard_generation")?;
        let stand = db.statement("stand")?;
        for _ in 0..32 {
            let previous = db.snapshot(|db| {
                verify(db)?;
                Ok(current(db)?.1)
            })?;
            let committed = db.txn(&[
                CallIn {
                    statement: guard,
                    args: &[Arg::Value(Uint(previous))],
                },
                CallIn {
                    statement: stand,
                    args: &[
                        Arg::Value(Bytes(&id)),
                        Arg::Value(Bytes(token)),
                        Arg::Value(Bytes(&epoch)),
                        Arg::Value(Text(result)),
                        Arg::Value(Text(actor)),
                        Arg::Value(Uint(at_ms)),
                        Arg::Value(Bytes(&digest)),
                        Arg::Value(Uint(record.len() as u64)),
                    ],
                },
            ])?;
            if committed {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })
}

/// What a candidate holds beyond the approved change.
pub(super) enum Beyond<'r, 'c> {
    /// The approved commits themselves, perhaps on a newer main.
    Nothing,
    /// Main changed this file as well or, with no path, was rewound.
    Moved(Option<&'c [u8]>),
    Files {
        approved: (&'r [review::Change<'c>], &'r [Step<'c>]),
        deltas: &'r [Delta<'c>],
        /// The commits that are not approved ones replayed.
        fresh: &'r [Fresh<'c>],
        contents: &'r mut dyn Contents,
    },
}

/// Compare a current candidate with what the owner approved. `visit`
/// also gets main's policy file at the candidate's base, never the
/// candidate's own.
pub(super) fn beyond<T, A: Reservations>(
    admission: &A,
    path: &Path,
    consent: &Consent,
    token: &[u8; 32],
    visit: impl FnOnce(Option<&[u8]>, Beyond<'_, '_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let (ticket, selected, (same, against, fork)) =
        Ticket::load(admission, path, token, |db, format, _, _, _| {
            let mut first = None;
            db.query("ticket", &[Arg::Value(Bytes(&consent.ticket))], |r| {
                let id = |n| Ok::<_, Failure>(Id::from_hex(format, text(&r, n)?));
                first = Some((id(1)?, id(2)?, id(3)?));
                Ok(())
            })?;
            let (tip, through, against) = first.ok_or_else(invalid)?;
            let mut now = None;
            db.query("ticket", &[Arg::Value(Bytes(token))], |r| {
                now = Some((
                    Id::from_hex(format, text(&r, 1)?),
                    Id::from_hex(format, text(&r, 2)?),
                ));
                Ok(())
            })?;
            // The same commits replayed onto a newer main.
            let fork = source_base(db, format, token)?;
            let same =
                now == Some((tip, through)) && source_base(db, format, &consent.ticket)? == fork;
            Ok((same, against.ok_or_else(invalid)?, fork))
        })?;
    let objects = connect(|db| Ok(Objects::open(path, &db.ready.store_id, false)?))?;
    let format = ticket.format;
    ticket.pair(selected)?.inspect(admission, |topic, onto| {
        let policy = match policy::read(onto)? {
            policy::Found::File(data) => Some(data),
            policy::Found::Missing => None,
        };
        let policy = policy.as_deref();
        // Main was rewound past the approval's base.
        if !onto.contains(against)? {
            return visit(policy, Beyond::Moved(None));
        }
        let mut moved = Vec::new();
        onto.diff_paths(against, &mut moved)?;
        let moved = weigh::records(admission, &moved)?;
        if same {
            let paths = returning(admission, onto, (fork, against), &moved)?;
            if !paths.is_empty() {
                let (raw, commits) = changes(&ticket, topic, onto)?;
                let (_, steps) = weigh::series(admission, &raw, bodies(&commits))?;
                if let Some(path) = weigh::touched(admission, &paths, &steps)? {
                    return visit(policy, Beyond::Moved(Some(path)));
                }
            }
            return visit(policy, Beyond::Nothing);
        }
        let (raw, commits) = changes(&ticket, topic, onto)?;
        let (combined, steps) = weigh::series(admission, &raw, bodies(&commits))?;
        let size = usize::try_from(consent.size).map_err(|_| invalid())?;
        if size > weigh::MAX_RECORD {
            return Err(invalid().into());
        }
        let record = reports::load(admission, objects.external(), &consent.change, size)?;
        let approved = weigh::Approved::parse(admission, &record)?;
        // Where the approved commits lie unchanged below new ones, the replay
        // itself says what they leave, merged by lines or not.
        if let Some((below, new)) = weigh::on_top(&approved.steps, &steps) {
            let paths = returning(admission, onto, (fork, against), &moved)?;
            if let Some(path) = weigh::touched(admission, &paths, below)? {
                return visit(policy, Beyond::Moved(Some(path)));
            }
            let (deltas, fresh) = weigh::above(admission, new)?;
            let mut contents = Closures {
                format,
                approved: Some(&approved),
                admission,
                topic,
                onto,
            };
            return visit(
                policy,
                Beyond::Files {
                    approved: (&approved.changes, &approved.steps),
                    deltas: &deltas,
                    fresh: &fresh,
                    contents: &mut contents,
                },
            );
        }
        let candidate = weigh::records(admission, combined)?;
        let fresh = weigh::unapproved(admission, &approved.steps, &steps)?;
        match weigh::deltas(admission, &approved.changes, &moved, &candidate)? {
            Err(path) => visit(policy, Beyond::Moved(Some(path))),
            Ok(deltas) => {
                let mut contents = Closures {
                    format,
                    approved: Some(&approved),
                    admission,
                    topic,
                    onto,
                };
                visit(
                    policy,
                    Beyond::Files {
                        approved: (&approved.changes, &approved.steps),
                        deltas: &deltas,
                        fresh: &fresh,
                        contents: &mut contents,
                    },
                )
            }
        }
    })
}

/// Weigh a current candidate under main's policy.
fn assess(
    admission: &impl Reservations,
    path: &Path,
    consent: &Consent,
    token: &[u8; 32],
) -> Result<Weight, Failure> {
    beyond(admission, path, consent, token, |policy, beyond| {
        let Some(Ok(policy)) = policy.map(policy::Policy::parse) else {
            return Ok(Weight::plain(Verdict::Policy));
        };
        match beyond {
            Beyond::Nothing => Ok(Weight::plain(Verdict::Minor)),
            Beyond::Moved(path) => Ok(Weight {
                verdict: Verdict::Moved,
                basis: Basis::Result,
                lines: 0,
                path: td_alloc::copy_vec(admission, path.unwrap_or_default())
                    .map_err(Error::from)?,
            }),
            Beyond::Files {
                approved,
                deltas,
                fresh,
                contents,
            } => weigh::weigh(admission, &policy, approved, deltas, fresh, contents),
        }
    })
}

/// Whether a failure may pass on its own. A record that is missing or
/// wrong stays so, and anything else about the candidate's contents does.
fn transient(failure: &Failure) -> bool {
    use io::ErrorKind::{InvalidData, NotFound, UnexpectedEof};
    match failure {
        Failure::Io(e) => !matches!(e.kind(), InvalidData | NotFound | UnexpectedEof),
        Failure::Pack(e) => matches!(e, Error::Allocation | Error::Read),
        Failure::Refs(e) => matches!(e, refs::Error::Allocation),
        _ => false,
    }
}

/// Failures in a row on one candidate, each followed by a longer wait,
/// after which the owner is asked. Kept by the process that lands.
#[derive(Default)]
pub(super) struct Retries(Vec<Retry>);

struct Retry {
    consent: [u8; 32],
    ticket: [u8; 32],
    failed: u32,
    until: Instant,
}

impl Retries {
    const LIMIT: u32 = 3;
    const WAIT: Duration = Duration::from_secs(15);

    fn waits(&self, consent: &[u8; 32], ticket: &[u8; 32], now: Instant) -> bool {
        self.0
            .iter()
            .any(|r| r.consent == *consent && r.ticket == *ticket && now < r.until)
    }

    /// Count a failure. Whether to stop trying.
    fn failed(
        &mut self,
        admission: &impl Reservations,
        consent: &[u8; 32],
        ticket: &[u8; 32],
        now: Instant,
    ) -> bool {
        // Only a branch's current candidate counts.
        self.0
            .retain(|r| r.consent != *consent || r.ticket == *ticket);
        let failed = 1 + self
            .0
            .iter()
            .find(|r| r.consent == *consent)
            .map_or(0, |r| r.failed);
        self.0.retain(|r| r.consent != *consent);
        if failed >= Self::LIMIT {
            return true;
        }
        let retry = Retry {
            consent: *consent,
            ticket: *ticket,
            failed,
            until: now + Self::WAIT * failed,
        };
        // Memory too short to count a failure is a failure to count.
        td_alloc::push_in(admission, &mut self.0, retry).is_err()
    }
}

/// Weigh one candidate and store the verdict.
fn settle(
    admission: &impl Reservations,
    path: &Path,
    consent: &Consent,
    ticket: &[u8; 32],
) -> Result<Weight, Failure> {
    let weight = assess(admission, path, consent, ticket)?;
    store(path, consent, ticket, &weight)?;
    Ok(weight)
}

/// Store a verdict. The first one stands, but for one that turned out
/// unreadable when landing.
fn store(
    path: &Path,
    consent: &Consent,
    ticket: &[u8; 32],
    weight: &Weight,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        apply(
            db,
            "weigh",
            &[
                Arg::Value(Bytes(&consent.id)),
                Arg::Value(Bytes(ticket)),
                Arg::Value(Text(weight.verdict.name())),
                Arg::Value(Uint(weight.lines)),
                Arg::Value(Bytes(&weight.path)),
                Arg::Value(Text(weight.basis.name())),
            ],
        )
    })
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

/// A full check a minor candidate still needs on the main it lands on.
pub(super) struct Wanted {
    pub(super) ticket: [u8; 32],
    pub(super) consent: [u8; 32],
    pub(super) key: [u8; 32],
    pub(super) check: Check,
}

/// The checks automatic landing waits for: of minor candidates whose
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

/// Whether a failure is this one candidate's own: not the connection's,
/// which the caller's loop handles, and not its displacement by a push, a
/// decision or a landing meanwhile.
fn own(failure: &Failure) -> bool {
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

/// One automatic landing pass over the active standing approvals, in the
/// order of the line: weigh each prepared candidate once and land at most
/// one whose checks pass; while a group is open, none but its next branch.
/// Main then moved, so the caller prepares again before the next. Whether
/// it landed one.
pub(super) fn pass(
    admission: &(impl Reservations + Sync),
    path: &Path,
    retries: &mut Retries,
    mut out: impl Write,
) -> Result<bool, Failure> {
    let consents = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        end_displaced(db)?;
        db.snapshot(|db| all(admission, db))
    })?;
    let turn = group::turn(admission, path)?;
    for consent in &consents {
        match one(admission, path, consent, &turn, retries, &mut out) {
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
    retries: &mut Retries,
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
            // An override or the owner's own approval is theirs to land.
            if matches!(state, "stale" | "landed" | "approved" | "overridden") {
                return Ok(None);
            }
            let weight = weight(admission, db, &consent.id, &ticket)?;
            let gate = opinion::gate(admission, db, &ticket)?;
            let review = opinion::wanted::progress(db, revision, gate)?;
            let ready = Ready {
                held: consent.held || gate.holds() || line::awaited(review),
                proof: match turn {
                    group::Turn::None if state == "pass" => {
                        match exact(db, &ticket, &checks.full)? {
                            Exact::Met(proof) => Some(proof),
                            Exact::Waits(_) => None,
                        }
                    }
                    group::Turn::Land(next) if next.covers(db, consent, revision, &ticket)? => {
                        Some(Proof {
                            key: next.key,
                            attempt: 0,
                            origin: ticket,
                        })
                    }
                    _ => None,
                },
                vouched: match turn {
                    group::Turn::Land(next) => Some(next.evidence),
                    _ => None,
                },
                paused: pause(db)?.paused,
                ticket,
                checks,
                weight,
            };
            Ok(Some(ready))
        })
    })?;
    let Some(ready) = ready else {
        return Ok(false);
    };
    let ticket = ready.ticket;
    if retries.waits(&consent.id, &ticket, Instant::now()) {
        return Ok(false);
    }
    match attempt(admission, path, consent, ready, out) {
        Err(e) if own(&e) => {
            report(&consent.topic, "landing", &e);
            if !transient(&e) || retries.failed(admission, &consent.id, &ticket, Instant::now()) {
                let weight = Weight::plain(Verdict::Unreadable);
                store(path, consent, &ticket, &weight)?;
                writeln!(out, "{} {} 0", weight.verdict.name(), consent.topic)?;
            }
            Ok(false)
        }
        result => result,
    }
}

/// A prepared candidate as one snapshot shows it.
struct Ready {
    ticket: [u8; 32],
    checks: Checks,
    /// Set once the required checks passed on what would land.
    proof: Option<Proof>,
    /// The evidence of the group's pass, where that is the proof.
    vouched: Option<[u8; 32]>,
    weight: Option<Weight>,
    paused: bool,
    /// The owner or agents' reviews do not let it land by itself.
    held: bool,
}

/// Weigh the candidate if it is new, and land it if it may.
fn attempt(
    admission: &(impl Reservations + Sync),
    path: &Path,
    consent: &Consent,
    ready: Ready,
    out: &mut impl Write,
) -> Result<bool, Failure> {
    let Ready {
        ticket,
        checks,
        proof,
        vouched: vouched_by,
        weight,
        paused,
        held,
    } = ready;
    let weight = match weight {
        Some(weight) => weight,
        None => {
            let weight = settle(admission, path, consent, &ticket)?;
            let (verdict, lines) = (weight.verdict.name(), weight.lines);
            writeln!(out, "{verdict} {} {lines}", consent.topic)?;
            weight
        }
    };
    let proof = match proof {
        Some(proof) if weight.verdict == Verdict::Minor && !paused && !held => proof,
        _ => return Ok(false),
    };
    let mut result = None;
    connect(|db| {
        db.query("ticket", &[Arg::Value(Bytes(&ticket))], |r| {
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
        (Some(evidence), record) => (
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
        proof: &proof,
        grouped: vouched_by.is_some(),
        full,
        record,
    };
    land::run(admission, path, &ticket, result, intent)?;
    writeln!(out, "landed {} {}", consent.topic, Id::Sha256(ticket))?;
    Ok(true)
}

/// `standing-approvals REPO`: the switch, then each active approval with
/// its candidate's state and weight.
fn list(admission: &impl Reservations, path: &Path, mut out: impl Write) -> Result<(), Failure> {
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
                    None => write!(out, " unprepared - unweighed 0 - - -")?,
                    Some(ticket) => {
                        let waits = mark.waits.as_ref();
                        let group = mark.group.as_ref();
                        let state = match waits {
                            _ if group.is_some() => "await-group",
                            Some(main) if main.failed() => "fail-main",
                            Some(_) => "await-main",
                            None if mark.state != "pass" => mark.state,
                            None if mark.gate.wait => "await-fix",
                            None if mark.gate.missing() => "await-review",
                            None => mark.state,
                        };
                        let weight = mark.weight.as_ref();
                        let (verdict, lines, basis) = weight.map_or(("unweighed", 0, "-"), |w| {
                            (w.verdict.name(), w.lines, w.basis.name())
                        });
                        write!(
                            out,
                            " {state} {} {verdict} {lines} {basis}",
                            Id::Sha256(ticket)
                        )?;
                        // What `job-log` and `retry-check` take.
                        let ids = match group {
                            Some(g) => [Some(g.key), g.check.job],
                            None => [waits.map(|w| w.key), waits.and_then(|w| w.check.job)],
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
            }
            Ok(())
        })
    })?;
    Ok(out.flush()?)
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
            let ticket = checks::digest(arg(ticket)?)?;
            let result = arg(result)?;
            if Id::from_hex(Format::Sha1, result).is_none()
                && Id::from_hex(Format::Sha256, result).is_none()
            {
                return Err(Failure::Usage);
            }
            let actor = overrides::CLI_ACTOR;
            create(admission, path, &ticket, result, actor, |_| Ok(()))
        }
        ("cancel-landing", (Some(id), None, None)) => {
            cancel(path, &checks::digest(arg(id)?)?, overrides::CLI_ACTOR)
        }
        ("hold-landing" | "release-landing", (Some(id), None, None)) => {
            let id = checks::digest(arg(id)?)?;
            hold(path, &id, command == "hold-landing")
        }
        ("front-landing", (Some(id), None, None)) => front(path, &checks::digest(arg(id)?)?),
        ("pause-landing", (None, None, None)) => pause_landing(path, overrides::CLI_ACTOR),
        ("resume-landing", (None, None, None)) => resume_landing(path, None, overrides::CLI_ACTOR),
        ("standing-approvals", (None, None, None)) => list(admission, path, out),
        ("land-ready", (None, None, None)) => {
            pass(admission, path, &mut Retries::default(), out).map(|_| ())
        }
        ("landing-policy", (None, None, None)) => policy::show(admission, path, out),
        _ => Err(Failure::Usage),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn a_wrong_record_is_final_and_short_memory_is_not() {
        let io = |kind| Failure::Io(kind);
        for (failure, passes) in [
            (io(io::ErrorKind::NotFound.into()), false),
            (invalid().into(), false),
            (io(io::ErrorKind::UnexpectedEof.into()), false),
            (Error::Checksum.into(), false),
            (Error::Missing.into(), false),
            (Failure::MergeCommit, false),
            (io(io::ErrorKind::OutOfMemory.into()), true),
            (io(io::ErrorKind::WouldBlock.into()), true),
            (Error::Allocation.into(), true),
            (refs::Error::Allocation.into(), true),
        ] {
            assert_eq!(transient(&failure), passes);
            assert!(own(&failure));
        }
        assert!(!own(&refs::Error::Stale.into()));
        // The database's socket gone for a moment says nothing of a record.
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::InvalidData] {
            assert!(!own(&Failure::Unreached(kind.into())));
        }
    }

    #[test]
    fn failures_in_a_row_wait_longer_and_then_ask() {
        let (all, none) = (Alloc::UNLIMITED, Alloc::new(0));
        let mut r = Retries::default();
        let (a, b, t, u) = ([1; 32], [2; 32], [3; 32], [4; 32]);
        let start = Instant::now();
        let after = |s| start + Duration::from_secs(s);
        assert!(!r.waits(&a, &t, start));
        assert!(!r.failed(&all, &a, &t, start));
        assert!(r.waits(&a, &t, after(14)) && !r.waits(&a, &t, after(15)));
        assert!(!r.waits(&b, &t, start) && !r.waits(&a, &u, start));
        assert!(!r.failed(&all, &a, &t, after(15)));
        assert!(r.waits(&a, &t, after(44)) && !r.waits(&a, &t, after(45)));
        // Another candidate starts over, another approval counts alone.
        assert!(!r.failed(&all, &b, &t, start));
        assert!(r.failed(&all, &a, &t, after(45)));
        assert!(!r.failed(&all, &a, &t, after(46)));
        assert!(!r.failed(&all, &a, &u, after(47)));
        assert!(!r.failed(&all, &a, &u, after(48)));
        assert!(r.failed(&all, &a, &u, after(49)));
        assert!(Retries::default().failed(&none, &a, &u, start));
    }
}
