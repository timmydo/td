//! Which push is checked next, and why another is not (DESIGN.md, "The
//! order of checks").
use super::*;
use opinion::Holder;
use queue::{Item, Queue};
use standing::{Lack, Mark, Place};
use std::time::{Duration, Instant};

/// A push moves up one turn for each of these it has waited.
const RISE_MS: u64 = 6 * 3_600_000;

/// What a push is to be checked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    Nothing,
    Result,
    Full,
    /// The full check that only its landing on this main needs.
    Exact,
}

/// What decides a push's turn.
#[derive(Clone, Copy)]
struct Push {
    due: Due,
    /// The owner keeps it out of the line.
    held: bool,
    /// Its candidate goes on another PR's, or is to since that came.
    stacked: bool,
    /// Its commits are over what a check takes.
    large: bool,
    /// The operator put the check due back.
    asked: bool,
    /// The check due was lost too often.
    lost: bool,
    /// The owner lets it land by itself.
    approved: bool,
    /// Who asked for a fix with a remark that holds it.
    fix: Option<Holder>,
    /// A review asks for a fix.
    wait: bool,
    /// It is to land after an issue that is open.
    after: bool,
    /// A review allows it, and none is awaited.
    reviewed: bool,
    /// Branches may land by themselves now.
    landing: bool,
    waited_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Turn {
    /// It takes seconds and is all its landing still waits for.
    Result,
    /// Approved and reviewed: it lands once it passes.
    Ready,
    Approved,
    Reviewed,
    Rest,
    /// The owner keeps it from landing, so its author only learns something.
    Held,
}

impl Turn {
    fn after(self, waited_ms: u64) -> Self {
        let mut turn = self;
        for _ in 0..waited_ms / RISE_MS {
            turn = match turn {
                Self::Rest => Self::Reviewed,
                Self::Reviewed => Self::Approved,
                Self::Approved => Self::Ready,
                Self::Result | Self::Ready | Self::Held => return turn,
            };
        }
        turn
    }
}

/// Why a push has no turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Why {
    Nothing,
    Owner,
    Below,
    Large,
    Lost,
    Fix,
    /// A remark holds it.
    Held(Holder),
    /// It waits for an issue.
    After,
    /// Nothing lands by itself now.
    Landing,
    Review,
}

impl Push {
    fn turn(&self) -> Result<Turn, Why> {
        // What only a landing by itself needs waits for all that lets it land.
        let exact = self.due == Due::Exact;
        let asked = self.asked && !exact;
        if self.due == Due::Nothing {
            Err(Why::Nothing)
        } else if self.held && exact {
            Err(Why::Owner)
        } else if self.stacked {
            Err(Why::Below)
        } else if self.large {
            Err(Why::Large)
        } else if self.lost {
            Err(Why::Lost)
        } else if self.due == Due::Result {
            let last = self.held && !asked;
            Ok(if last { Turn::Held } else { Turn::Result })
        } else if asked {
            Ok(Turn::Ready)
        } else if let Some(who) = self.fix {
            Err(Why::Held(who))
        } else if self.wait {
            Err(Why::Fix)
        } else if self.after {
            Err(Why::After)
        } else if exact && !self.landing {
            Err(Why::Landing)
        } else if exact && !self.reviewed {
            Err(Why::Review)
        } else if self.held {
            Ok(Turn::Held)
        } else {
            let turn = match (self.approved, self.reviewed) {
                (true, true) => Turn::Ready,
                (true, false) => Turn::Approved,
                (false, true) => Turn::Reviewed,
                (false, false) => Turn::Rest,
            };
            Ok(turn.after(self.waited_ms))
        }
    }
}

/// The check of a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Record,
    Full,
    /// The full check that only its landing on this main needs.
    Exact,
}

pub(super) struct Step {
    pub(super) turn: Turn,
    /// The older push, by its number; one of the line may stand for another.
    since: u64,
    nth: u64,
    pub(super) item: usize,
    pub(super) kind: Kind,
    /// It is in the line.
    pub(super) lined: bool,
    /// The number of the check that covers it with others of the line.
    together: Option<u64>,
}

/// The checks to hand out, the first one first.
#[derive(Default)]
pub(super) struct Plan {
    pub(super) steps: Vec<Step>,
    /// Each push and why it has none, in the order of the queue.
    why: Vec<(u64, Option<Why>)>,
    /// Those of the line on another PR have no step. The one below takes them
    /// into its group: its number, once for each.
    above: Vec<u64>,
    /// The line waits for those of it that are checked or land now.
    under_way: bool,
    /// The line waits for those checked together, and none lands while the
    /// owner pauses that.
    paused: bool,
    /// Some of those cannot land for this.
    lack: Option<Lack>,
    /// Some of the line land or are prepared now, or their group ends, which
    /// takes seconds.
    pub(super) settling: bool,
    /// Where all that the line waits for are checks that may end as soon: the
    /// candidates whose full check runs. Of documents only, it does.
    brief: Option<Vec<[u8; 32]>>,
    /// A builder without room, if who shows this asked for one.
    pub(super) short: Option<pool::Short>,
    /// An update waits for the running full checks, and no other starts.
    restart: bool,
}

/// Since when an endpoint hands out no full check, and on which main.
#[derive(Clone, Copy, Default)]
pub(super) struct Patience(Option<(Id, Instant)>);

impl Patience {
    /// So a preparation or a landing that hangs stops no checks, nor does the
    /// want of the service that lands.
    const LONGEST: Duration = Duration::from_secs(120);

    /// A test waits less.
    fn longest() -> Duration {
        #[cfg(debug_assertions)]
        if let Some(seconds) =
            std::env::var_os("TD_FORGE_TEST_SETTLING").and_then(|v| v.to_str()?.parse().ok())
        {
            return Duration::from_secs(seconds);
        }
        Self::LONGEST
    }

    /// Whether full checks wait, as some of the line are `settling`.
    pub(super) fn waits(&mut self, settling: bool, main: Id, now: Instant) -> bool {
        let began = self.0.filter(|(at, _)| *at == main);
        self.0 = settling.then(|| began.unwrap_or((main, now)));
        self.0
            .is_some_and(|(_, since)| now.duration_since(since) < Self::longest())
    }
}

/// What a push waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Said {
    /// The approved PRs that are checked or land now.
    Line,
    /// The same, where they cannot land for this.
    Lack(Lack),
    /// The same, where automatic landing is paused.
    Paused,
    /// The restart that an installed update waits for.
    Restart,
    /// A builder, after so many other checks.
    Turn(usize),
    Not(Why),
}

impl std::fmt::Display for Said {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Line => "Waiting for approved PRs that are checked or land now",
            Self::Lack(Lack::Room) => {
                "Waiting for approved PRs that passed, but the repository is full: \
                 they land once the operator makes room with repack-main or more memory"
            }
            Self::Lack(Lack::Disk) => {
                "Waiting for approved PRs that passed, but the forge's disk is full: \
                 they land once the operator frees space on it"
            }
            Self::Paused => {
                "Waiting for approved PRs that are checked together, and automatic landing is paused"
            }
            Self::Restart => "Waiting for the forge to restart",
            Self::Turn(0) => "Waiting for a builder: it is next",
            Self::Turn(1) => "Waiting for a builder: 1 check goes first",
            Self::Turn(n) => {
                return write!(f, "Waiting for a builder: {n} checks go first");
            }
            Self::Not(Why::Nothing) => "No check is due",
            Self::Not(Why::Owner) => "On hold until the owner releases it",
            Self::Not(Why::Below) => "Waiting for the PR below",
            Self::Not(Why::Large) => "Too large to check: a check takes at most 256 MiB of commits",
            Self::Not(Why::Lost) => {
                "Its check ended twice without a result: push again or retry it"
            }
            Self::Not(Why::Fix) => "No full check: a review asks for a fix. Push one",
            Self::Not(Why::Held(Holder::Owner)) => {
                "No full check: the owner asked for a fix. Push one"
            }
            Self::Not(Why::Held(Holder::Agent)) => "No full check: an agent holds it. Push a fix",
            Self::Not(Why::After) => "No full check: it waits for an issue",
            Self::Not(Why::Landing) => "Waiting for automatic landing, which is paused or off",
            Self::Not(Why::Review) => "Waiting for a review that allows it",
        })
    }
}

impl Said {
    /// Whether a page that names the owner's hold, the PR below and an issue
    /// it waits for, and of an approved branch the checks lost and what its
    /// landing waits for, does not say it already.
    pub(super) fn news(&self, approved: bool) -> bool {
        match self {
            Self::Not(Why::Owner | Why::Below | Why::After) => false,
            Self::Not(Why::Lost | Why::Landing | Why::Review) => !approved,
            _ => true,
        }
    }
}

/// Said of a push, and how many approved ones its check may cover too.
#[derive(Clone, Copy)]
pub(super) struct Told {
    pub(super) said: Said,
    /// For a full check that waits for a builder.
    short: Option<pool::Short>,
    /// Only for a full check of one in the line that may go with others.
    with: Option<usize>,
}

impl std::fmt::Display for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.said)?;
        if let Some(short) = &self.short {
            write!(f, ". {short}")?;
        }
        match self.with {
            None => Ok(()),
            Some(0) => f.write_str(". It is checked by itself"),
            Some(1) => f.write_str(". Checked together with up to 1 other approved PR"),
            Some(n) => write!(f, ". Checked together with up to {n} other approved PRs"),
        }
    }
}

/// A check that a builder may take, or that was lost too often.
#[derive(Clone, Copy)]
struct Found {
    kind: Kind,
    lost: bool,
    asked: bool,
}

/// The check an item needs next, if `mark` is its standing approval.
fn next(item: &Item, mark: Option<&Mark>) -> Option<Found> {
    let p = item
        .prepared
        .as_ref()
        .filter(|_| item.disposition == "pending")?;
    if matches!(p.state, "stale" | "landed" | "approved" | "overridden") {
        return None;
    }
    let record = p.checks.record.as_ref();
    let (kind, check) = if p.checks.full.state != "pass" {
        (Kind::Full, &p.checks.full)
    } else if let Some(record) = record.filter(|r| r.state != "pass") {
        (Kind::Record, record)
    } else {
        (Kind::Exact, &mark?.waits.as_ref()?.check)
    };
    check.due().then(|| Found {
        kind,
        lost: check.given_up(),
        asked: check.asked,
    })
}

/// When the push was first prepared. A move of main prepares it again.
fn since(db: &mut Db<'_>, item: &Item) -> Result<Option<u64>, Failure> {
    let first = item.prepared.as_ref().map(|p| p.prepared_ms);
    if item.sequence <= 1 {
        return Ok(first);
    }
    let mut at = None;
    let args = [Arg::Value(Uint(item.revision)), Arg::Value(Uint(1))];
    db.query("queued", &args, |r| {
        at = Some(number(&r, 6)?);
        Ok(())
    })?;
    Ok(at.or(first))
}

impl Push {
    fn new(
        root: &File,
        items: &[Item],
        item: &Item,
        mark: Option<&Mark>,
        found: Option<Found>,
        landing: bool,
    ) -> Result<Self, Failure> {
        let large = match (&found, &item.prepared) {
            (Some(_), Some(p)) => notes::LARGE.has(root, &p.ticket)?,
            _ => false,
        };
        Ok(Self {
            due: match found.map(|f| f.kind) {
                None => Due::Nothing,
                Some(Kind::Record) => Due::Result,
                Some(Kind::Full) => Due::Full,
                Some(Kind::Exact) => Due::Exact,
            },
            held: mark.is_some_and(|m| m.consent.held),
            stacked: item.state() == "stacked" || item.overtaken(items),
            large,
            lost: found.is_some_and(|f| f.lost),
            asked: found.is_some_and(|f| f.asked),
            approved: mark.is_some(),
            wait: item.gate.wait,
            after: item.gate.awaits.holds(),
            fix: item.gate.held,
            reviewed: !item.gate.missing() && !standing::awaited(item.review),
            landing,
            waited_ms: 0,
        })
    }
}

/// Whether branches land by themselves now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Landing {
    On,
    /// The owner paused it, and main's policy allows it.
    Paused,
    Off,
}

impl Plan {
    /// Order the checks that the queue's items need, whose gates are read.
    pub(super) fn new(
        admission: &impl Reservations,
        path: &Path,
        items: &[Item],
        marks: &[Mark],
        landing: Landing,
    ) -> Result<Self, Failure> {
        let short = |_| Failure::Refs(refs::Error::Allocation);
        let paused = landing == Landing::Paused;
        let landing = landing == Landing::On;
        let in_line = |m: &&Mark| matches!(m.place, Place::Nth(_));
        let mark = |item: &Item| marks.iter().find(|m| m.consent.topic == item.name);
        let root = directory(path)?;
        let mut pushes = Vec::new();
        for item in items {
            // A group's check stands for the full ones of its branches. For
            // its second run any of theirs has the turn.
            let group = mark(item).and_then(|m| m.group.as_ref());
            let grouped = group.is_some_and(|g| !g.runs_again());
            let found = next(item, mark(item)).filter(|f| !grouped || f.kind == Kind::Record);
            let push = Push::new(&root, items, item, mark(item), found, landing)?;
            td_alloc::push_in(admission, &mut pushes, (push, found)).map_err(short)?;
        }
        // Only one that others go before for now needs its age.
        let young = |push: &Push| {
            let rises = |turn| !matches!(turn, Turn::Result | Turn::Ready | Turn::Held);
            push.turn().is_ok_and(rises)
        };
        if pushes.iter().any(|(push, _)| young(push)) {
            let now = checks::timestamp_ms();
            connect(|db| {
                db.snapshot(|db| {
                    for ((push, _), item) in pushes.iter_mut().zip(items) {
                        if young(push) {
                            let since = since(db, item)?;
                            push.waited_ms = since.map_or(0, |at| now.saturating_sub(at));
                        }
                    }
                    Ok(())
                })
            })?;
        }
        let mut under_way = false;
        let mut brief = Some(Vec::new());
        for (mark, doing) in group::under_way(items, marks).filter(|_| landing) {
            under_way = true;
            match (doing, mark.ticket, &mut brief) {
                (group::Doing::Full, Some(ticket), Some(brief)) => {
                    td_alloc::push_in(admission, brief, ticket).map_err(short)?;
                }
                (group::Doing::Result | group::Doing::Lands, ..) => {}
                _ => brief = None,
            }
        }
        let mut plan = Self {
            steps: Vec::new(),
            why: Vec::new(),
            above: Vec::new(),
            under_way,
            brief: brief.filter(|_| under_way),
            // As `group::next` has it.
            paused: paused && marks.iter().filter(in_line).any(|m| m.group.is_some()),
            lack: marks.iter().filter(in_line).find_map(|m| m.lack),
            settling: landing && group::settling(items, marks),
            short: None,
            restart: restart::held(),
        };
        let covers = match landing {
            true => group::checks(admission, marks)?,
            false => Vec::new(),
        };
        for (at, (item, (push, found))) in items.iter().zip(&pushes).enumerate() {
            let turn = push.turn();
            td_alloc::push_in(admission, &mut plan.why, (item.revision, turn.err()))
                .map_err(short)?;
            let mark = mark(item);
            let nth = mark.and_then(|m| match m.place {
                Place::Nth(n) => Some(n),
                _ => None,
            });
            let covered = nth.and_then(|n| usize::try_from(n).ok()?.checked_sub(1));
            let together = covered.and_then(|at| covers.get(at).copied());
            if let (Err(Why::Below), false, Some(check)) = (turn, push.large, together) {
                td_alloc::push_in(admission, &mut plan.above, check).map_err(short)?;
            }
            let (Ok(turn), Some(found)) = (turn, found) else {
                continue;
            };
            // The open group's second run goes before the rest of the line.
            let opened = mark.is_some_and(|m| m.group.is_some());
            let place = nth.map(|n| if opened { 0 } else { n });
            // Only turn 2 keeps the line's order.
            let since = match place {
                Some(n) if turn == Turn::Ready => oldest(marks, n),
                _ => item.revision,
            };
            let step = Step {
                turn,
                since,
                nth: place.unwrap_or(u64::MAX),
                item: at,
                kind: found.kind,
                lined: nth.is_some(),
                together,
            };
            td_alloc::push_in(admission, &mut plan.steps, step).map_err(short)?;
        }
        plan.steps
            .sort_unstable_by_key(|s| (s.turn, s.since, s.nth, s.item));
        Ok(plan)
    }

    /// Every check of the only item. A retry names the state of one.
    fn every(admission: &impl Reservations) -> Result<Self, Failure> {
        let mut steps = Vec::new();
        for kind in [Kind::Record, Kind::Full, Kind::Exact] {
            let step = Step {
                turn: Turn::Ready,
                since: 0,
                nth: 0,
                item: 0,
                kind,
                lined: false,
                together: None,
            };
            td_alloc::push_in(admission, &mut steps, step).map_err(|_| refs::Error::Allocation)?;
        }
        Ok(Self {
            steps,
            why: Vec::new(),
            above: Vec::new(),
            under_way: false,
            paused: false,
            lack: None,
            settling: false,
            brief: None,
            short: None,
            restart: false,
        })
    }

    pub(super) fn tell(&self, revision: u64) -> Option<Told> {
        let said = self.say(revision)?;
        let run = |s: &Step| s.together.filter(|_| s.kind != Kind::Record);
        let item = self.why.iter().position(|(r, _)| *r == revision);
        let own = self.steps.iter().find(|s| Some(s.item) == item);
        // Which checks go first after a restart is not known yet.
        let own = own.filter(|_| said != Said::Restart);
        let with = own.and_then(run).map(|own| {
            let steps = self.steps.iter().filter_map(run);
            let all = steps.chain(self.above.iter().copied());
            all.filter(|n| *n == own)
                .count()
                .min(group::MOST)
                .saturating_sub(1)
        });
        let full = own.is_some_and(|s| s.kind != Kind::Record);
        let short = self.short.filter(|_| full && matches!(said, Said::Turn(_)));
        Some(Told { said, short, with })
    }

    /// What a push waits for, by its number, if a check of it is due.
    fn say(&self, revision: u64) -> Option<Said> {
        let item = self.why.iter().position(|(r, _)| *r == revision)?;
        if let Some((_, Some(why))) = self.why.get(item).copied() {
            return (why != Why::Nothing).then_some(Said::Not(why));
        }
        let at = self.steps.iter().position(|s| s.item == item)?;
        let (before, [own, ..]) = self.steps.split_at_checked(at)? else {
            return None;
        };
        if self.restart && own.kind != Kind::Record {
            return Some(Said::Restart);
        }
        if self.waits(own) {
            return Some(match self.lack {
                _ if self.paused => Said::Paused,
                Some(lack) => Said::Lack(lack),
                None => Said::Line,
            });
        }
        let run = |s: &Step| s.together.filter(|_| s.kind != Kind::Record);
        let own = run(own);
        // Those that are checked together take one check.
        let counts = |(at, step): &(usize, &Step)| match run(step) {
            None => true,
            shared if shared == own => false,
            shared => before.iter().take(*at).all(|s| run(s) != shared),
        };
        let first = before.iter().enumerate().filter(|(_, s)| !self.waits(s));
        Some(Said::Turn(first.filter(counts).count()))
    }

    /// Whether nothing that the line waits for says why its next check does:
    /// the line changed since it was read.
    pub(super) fn moved(&self, wait: bool) -> bool {
        wait && !self.under_way && !self.paused
    }

    /// Whether it is a check of the line that others of the line hold up.
    pub(super) fn waits(&self, step: &Step) -> bool {
        (self.under_way || self.paused) && step.lined && step.kind != Kind::Record
    }

    /// Whether the line's next check waits, but for no longer than a small
    /// slot would run, so that a full one begun now would keep it back.
    pub(super) fn moments(
        &self,
        mut document: impl FnMut(&[u8; 32]) -> Result<bool, Failure>,
    ) -> Result<bool, Failure> {
        let Some(brief) = &self.brief else {
            return Ok(self.settling);
        };
        for ticket in brief {
            if !document(ticket)? {
                return Ok(self.settling);
            }
        }
        Ok(true)
    }

    /// Whether a full check waits for a builder only. One of a push on hold
    /// has time.
    fn full(&self) -> bool {
        let full = |s: &Step| s.kind != Kind::Record && s.turn != Turn::Held && !self.waits(s);
        self.steps.iter().any(full)
    }
}

/// The oldest push that the line's `nth` stands for: its own, or that of one
/// further on, which it goes before. The owner's front is before all.
fn oldest(marks: &[Mark], nth: u64) -> u64 {
    let place = |m: &Mark| matches!(m.place, Place::Nth(n) if n >= nth);
    let least = |fronted| {
        let mine = |m: &&Mark| place(m) && m.consent.fronted() == fronted;
        let some = marks.iter().filter(mine);
        some.map(|m| m.consent.revision).min()
    };
    match least(true) {
        Some(_) => 0,
        None => least(false).unwrap_or(0),
    }
}

/// The queue with its order.
pub(super) struct Look {
    pub(super) queue: Queue,
    pub(super) marks: Vec<Mark>,
    /// Whether main's policy lets anything land by itself, if any may.
    pub(super) allowed: bool,
    pub(super) plan: Plan,
    /// The owner paused automatic landing.
    pub(super) paused: bool,
}

impl Look {
    pub(super) fn new(admission: &impl Reservations, path: &Path) -> Result<Self, Failure> {
        let queue = queue::select(admission, path, queue::View::Blockers)?;
        if queue.items.is_empty() {
            return Self::of(admission, path, queue, None);
        }
        let marked = standing::marks(admission, path, &queue.items)?;
        Self::of(admission, path, queue, Some(marked))
    }

    fn of(
        admission: &impl Reservations,
        path: &Path,
        queue: Queue,
        marked: Option<(standing::Pause, Vec<Mark>)>,
    ) -> Result<Self, Failure> {
        let (paused, marks) = match marked {
            Some((pause, marks)) => (pause.paused, marks),
            None => (false, Vec::new()),
        };
        let allowed = !marks.is_empty() && standing::allowed(admission, path)?;
        let landing = match (allowed, paused) {
            (false, _) => Landing::Off,
            (true, true) => Landing::Paused,
            (true, false) => Landing::On,
        };
        let plan = Plan::new(admission, path, &queue.items, &marks, landing)?;
        Ok(Self {
            queue,
            marks,
            allowed,
            plan,
            paused,
        })
    }

    /// Every check of one candidate, for the operator's retry. Neither its
    /// place nor a review keeps it back.
    pub(super) fn again(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
    ) -> Result<Self, Failure> {
        let queue = queue::select(admission, path, queue::View::Ticket(ticket))?;
        let (_, marks) = standing::marks(admission, path, &queue.items)?;
        let undecided = |item: &Item| {
            item.disposition == "pending"
                && !matches!(
                    item.state(),
                    "stale" | "landed" | "approved" | "overridden" | "stacked"
                )
        };
        Ok(Self {
            allowed: !marks.is_empty() && standing::allowed(admission, path)?,
            plan: match queue.items.iter().any(undecided) {
                true => Plan::every(admission)?,
                false => Plan::default(),
            },
            queue,
            marks,
            paused: false,
        })
    }
}

/// Whether a builder took the job, and if so by itself, not on the
/// operator's retry.
fn taken(db: &mut Db<'_>, job: &[u8; 32]) -> Result<Option<bool>, Failure> {
    let mut taken = None;
    db.query("job_builder", &[Arg::Value(Bytes(job))], |r| {
        // A retry has waited for nothing.
        taken = Some(number(&r, 4)? != 0);
        Ok(())
    })?;
    Ok(taken)
}

/// End the running full check of each push that a review sends back or that
/// waits for an issue, if another push waits for one: nothing lands on it. It
/// is no lost attempt.
pub(super) fn make_way(admission: &impl Reservations, path: &Path) -> Result<(), Failure> {
    let any = connect(|db| {
        db.snapshot(|db| {
            let mut any = false;
            db.query("stopped_running", &[], |_| {
                any = true;
                Ok::<_, Failure>(())
            })?;
            Ok(any)
        })
    })?;
    if !any {
        return Ok(());
    }
    let queue = queue::select(admission, path, queue::View::Blockers)?;
    let marked = standing::marks(admission, path, &queue.items)?;
    let mut jobs = Vec::new();
    let stopped = |gate: &opinion::Gate| gate.asks_fix() || gate.awaits.holds();
    for item in queue.items.iter().filter(|item| stopped(&item.gate)) {
        let mark = marked.1.iter().find(|m| m.consent.topic == item.name);
        let own = item.prepared.as_ref().map(|p| (&p.checks.full, false));
        let exact = mark.and_then(|m| m.waits.as_ref());
        let exact = exact.map(|main| (&main.check, true));
        for (check, exact) in own.into_iter().chain(exact) {
            if let Some(job) = check.job.filter(|_| check.state == "running") {
                td_alloc::push_in(admission, &mut jobs, (job, exact))
                    .map_err(|_| refs::Error::Allocation)?;
            }
        }
    }
    if jobs.is_empty() || !Look::of(admission, path, queue, Some(marked))?.plan.full() {
        return Ok(());
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        for (job, exact) in &jobs {
            // The operator's word counts for the push's own check only.
            if !taken(db, job)?.is_some_and(|waited| waited || *exact) {
                continue;
            }
            match apply(db, "end_exact", &[Arg::Value(Bytes(job))]) {
                // It ended by itself meanwhile.
                Ok(()) | Err(Failure::Refs(refs::Error::Stale)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    const REST: Push = Push {
        due: Due::Full,
        held: false,
        stacked: false,
        large: false,
        lost: false,
        asked: false,
        approved: false,
        fix: None,
        wait: false,
        after: false,
        reviewed: false,
        landing: true,
        waited_ms: 0,
    };

    /// Every state: the first reason that applies, else the turn.
    #[test]
    fn each_state_has_its_turn_or_a_reason() {
        let mut seen = 0;
        for bits in 0..1u32 << 11 {
            let bit = |n: u32| bits >> n & 1 == 1;
            for due in [Due::Nothing, Due::Result, Due::Full, Due::Exact] {
                let push = Push {
                    due,
                    held: bit(0),
                    stacked: bit(1),
                    large: bit(2),
                    lost: bit(3),
                    asked: bit(7),
                    wait: bit(4),
                    after: bit(10),
                    approved: bit(5),
                    reviewed: bit(6),
                    landing: bit(8),
                    fix: bit(9).then_some(Holder::Agent),
                    waited_ms: 0,
                };
                let exact = due == Due::Exact;
                let asked = push.asked && !exact;
                // The first row that fits, as DESIGN.md lists them.
                let rows = [
                    (due == Due::Nothing, Err(Why::Nothing)),
                    (push.held && exact, Err(Why::Owner)),
                    (push.stacked, Err(Why::Below)),
                    (push.large, Err(Why::Large)),
                    (push.lost, Err(Why::Lost)),
                    (due == Due::Result && push.held && !asked, Ok(Turn::Held)),
                    (due == Due::Result, Ok(Turn::Result)),
                    (asked, Ok(Turn::Ready)),
                    (push.fix.is_some(), Err(Why::Held(Holder::Agent))),
                    (push.wait, Err(Why::Fix)),
                    (push.after, Err(Why::After)),
                    (exact && !push.landing, Err(Why::Landing)),
                    (exact && !push.reviewed, Err(Why::Review)),
                    (push.held, Ok(Turn::Held)),
                    (push.approved && push.reviewed, Ok(Turn::Ready)),
                    (push.approved, Ok(Turn::Approved)),
                    (push.reviewed, Ok(Turn::Reviewed)),
                    (true, Ok(Turn::Rest)),
                ];
                let want = rows.iter().find(|(fits, _)| *fits).unwrap().1;
                assert_eq!(push.turn(), want, "{due:?} {bits:010b}");
                // No wait brings back what has no turn.
                let old = Push {
                    waited_ms: u64::MAX,
                    ..push
                };
                let later = want.map(|t| match t {
                    Turn::Result | Turn::Held => t,
                    _ => Turn::Ready,
                });
                assert_eq!(old.turn(), later, "{due:?} {bits:010b}");
                seen += 1;
            }
        }
        assert_eq!(seen, 4 << 11);
    }

    #[test]
    fn a_push_rises_every_six_hours() {
        for (hours, approved, reviewed, turn) in [
            (5, false, false, Turn::Rest),
            (6, false, false, Turn::Reviewed),
            (12, false, false, Turn::Approved),
            (17, false, false, Turn::Approved),
            (18, false, false, Turn::Ready),
            (12, false, true, Turn::Ready),
            (5, true, false, Turn::Approved),
            (6, true, false, Turn::Ready),
            (900, true, true, Turn::Ready),
        ] {
            let push = Push {
                approved,
                reviewed,
                waited_ms: hours * HOUR,
                ..REST
            };
            assert_eq!(push.turn(), Ok(turn), "{hours}");
        }
    }

    /// A new approved and reviewed push every hour, and one check an hour:
    /// a push that nobody looked at still gets its check.
    #[test]
    fn new_pushes_do_not_keep_an_old_one_back() {
        let mut waiting = vec![(0, false)];
        let checked = (0..48).find(|&hour| {
            waiting.push((hour + 1, true));
            waiting.sort_by_key(|&(at, ready)| {
                let push = Push {
                    approved: ready,
                    reviewed: ready,
                    waited_ms: (hour + 1 - at) * HOUR,
                    ..REST
                };
                (push.turn().unwrap(), at)
            });
            waiting.remove(0) == (0, false)
        });
        assert_eq!(checked, Some(17));
    }

    fn step(item: usize, turn: Turn, kind: Kind, together: Option<u64>) -> Step {
        Step {
            turn,
            since: 0,
            nth: 0,
            item,
            kind,
            lined: together.is_some(),
            together,
        }
    }

    /// The second is checked alone, so it parts the line into groups.
    #[test]
    fn each_group_of_the_line_takes_one_check() {
        let mut steps: Vec<_> = [Some(0), None, Some(1), Some(1)]
            .into_iter()
            .enumerate()
            .map(|(item, run)| step(item, Turn::Ready, Kind::Full, run))
            .collect();
        steps.push(step(4, Turn::Rest, Kind::Full, None));
        let plan = Plan {
            steps,
            why: (0..5).map(|n| (n, None)).collect(),
            ..Plan::default()
        };
        let said = [0, 1, 2, 3, 4].map(|n| match plan.say(n) {
            Some(Said::Turn(checks)) => checks,
            _ => usize::MAX,
        });
        assert_eq!(said, [0, 1, 2, 2, 3]);
        // Only those of the same group are promised a shared check.
        let with = [0, 1, 2, 3, 4].map(|n| plan.tell(n).and_then(|told| told.with));
        assert_eq!(with, [Some(0), None, Some(1), Some(1), None]);
    }

    #[test]
    fn a_waiting_push_says_how_many_checks_go_first() {
        let mut plan = Plan {
            above: Vec::new(),
            under_way: false,
            paused: false,
            lack: None,
            settling: false,
            brief: None,
            short: None,
            restart: false,
            steps: vec![
                step(3, Turn::Result, Kind::Record, Some(0)),
                step(1, Turn::Ready, Kind::Full, Some(0)),
                step(4, Turn::Ready, Kind::Exact, Some(0)),
                step(0, Turn::Ready, Kind::Full, None),
                step(2, Turn::Rest, Kind::Full, None),
            ],
            why: vec![
                (0, None),
                (1, None),
                (2, None),
                (3, None),
                (4, None),
                (5, Some(Why::Fix)),
                (6, Some(Why::Nothing)),
            ],
        };
        let said = |n| plan.say(n).map(|s| s.to_string()).unwrap_or_default();
        assert_eq!(said(3), "Waiting for a builder: it is next");
        // The line's two are checked together.
        for at in [1, 4] {
            assert_eq!(said(at), "Waiting for a builder: 1 check goes first");
        }
        // A builder without room is named where a full check waits for one.
        plan.short = Some(pool::Short {
            name: td_alloc::SmallText::copy("box").unwrap(),
            free: 31,
            needed: 32,
        });
        for (at, full) in [(3, false), (0, true), (2, true), (5, false)] {
            let told = plan.tell(at).unwrap().to_string();
            let short = told.contains(". box takes no checks: 31 GB free, 32 needed");
            assert_eq!(short, full, "{told}");
        }
        let said = |n| plan.say(n).map(|s| s.to_string()).unwrap_or_default();
        assert_eq!(said(0), "Waiting for a builder: 2 checks go first");
        assert_eq!(said(2), "Waiting for a builder: 3 checks go first");
        assert_eq!(said(5), "No full check: a review asks for a fix. Push one");
        assert_eq!(said(6), "");
        assert_eq!(said(7), "");
        // While one of the line is checked, only those outside it go on.
        plan.under_way = true;
        let said = |n| plan.say(n).map(|s| s.to_string()).unwrap_or_default();
        for at in [1, 4] {
            assert_eq!(said(at), Said::Line.to_string());
        }
        assert_eq!(said(0), "Waiting for a builder: 1 check goes first");
        assert_eq!(said(2), "Waiting for a builder: 2 checks go first");
        // What passed may lack the room to land, or the owner's leave.
        for (lack, paused, why) in [
            (Some(Lack::Room), false, "the repository is full"),
            (Some(Lack::Disk), false, "the forge's disk is full"),
            (None, true, "automatic landing is paused"),
        ] {
            (plan.lack, plan.paused, plan.under_way) = (lack, paused, !paused);
            let said = |n| plan.say(n).map(|s| s.to_string()).unwrap_or_default();
            for (at, waits) in [(1, true), (4, true), (0, false), (2, false), (3, false)] {
                assert_eq!(said(at).contains(why), waits, "{at}");
            }
            assert_eq!(said(0), "Waiting for a builder: 1 check goes first");
        }
    }

    #[test]
    fn a_full_check_waits_for_no_long_one_of_the_line() {
        let document = [1; 32];
        for (settling, brief, waits) in [
            (false, None, false),
            (true, None, true),
            // A result check alone.
            (false, Some(vec![]), true),
            (false, Some(vec![document]), true),
            (false, Some(vec![document, [2; 32]]), false),
            (true, Some(vec![[2; 32]]), true),
        ] {
            let mut plan = Plan::every(&td_alloc::Alloc::UNLIMITED).ok().unwrap();
            (plan.settling, plan.brief) = (settling, brief);
            let moments = plan.moments(|ticket| Ok(*ticket == document));
            assert_eq!(moments.ok(), Some(waits), "{settling} {:?}", plan.brief);
        }
    }

    #[test]
    fn an_endpoint_waits_two_minutes_for_each_main() {
        let (one, two) = (Id::Sha1([1; 20]), Id::Sha1([2; 20]));
        let start = Instant::now();
        let mut patience = Patience::default();
        for (at, settling, main, waits) in [
            (0, false, one, false),
            // From the first look on, not from the last.
            (10, true, one, true),
            (129, true, one, true),
            (130, true, one, false),
            (500, true, one, false),
            // A landing is progress.
            (501, true, two, true),
            (620, true, two, true),
            (621, true, two, false),
            // Nothing is awaited, and later something else is.
            (622, false, two, false),
            (900, true, two, true),
            (1020, true, two, false),
        ] {
            let now = start + Duration::from_secs(at);
            assert_eq!(patience.waits(settling, main, now), waits, "{at}");
        }
    }
}
