//! Decisions that name a branch instead of its candidate, and `land-now`,
//! which lands several without checks (DESIGN.md, "Landing by name").
use super::*;
use queue::{Item, Queue};
use std::time::{Duration, Instant};

const HEADS: &str = "refs/heads/";
/// The forge prepares every 5 seconds, so this finds it done soon after.
const LOOK: Duration = Duration::from_secs(2);
/// How often a wait says that it goes on, which finds a lost connection.
const TELL: Duration = Duration::from_secs(20);
/// How long the forge may get no further before the wait for it ends. One
/// replay takes seconds; the longest single step, the check of the whole
/// history to rebuild an index, takes minutes.
const PATIENCE: Duration = Duration::from_secs(600);
/// The fewest digits that name a push, as Git shows them.
const DIGITS: usize = 7;
/// The digits of a commit that a line shows.
const SHOWN: usize = 12;

/// The commands that take NAME[:TIP] in place of TICKET RESULT.
pub(super) const COMMANDS: &[&str] = &["approve", "override-checks", "land", "land-when-ready"];

/// Why a branch cannot land now, after its name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Is(&'static str),
    /// It goes on this open PR.
    On(String),
    /// The same, before it has a candidate.
    After(String),
    /// Its newest push is this one.
    Pushed(Id),
    /// What landed of it was this push.
    Landed(Id),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Is(why) => f.write_str(why),
            Self::On(name) => write!(f, "it goes on {}, which has not landed", short(name)),
            Self::After(name) => write!(
                f,
                "the forge has not prepared it yet: it goes on {}, which comes first",
                short(name)
            ),
            Self::Pushed(tip) => write!(f, "it was pushed again, its newest push is {tip}"),
            Self::Landed(tip) => write!(f, "another push of it landed, {tip}"),
        }
    }
}

fn stop(why: &'static str) -> Failure {
    Failure::Unlandable(Stop::Is(why))
}

fn short(name: &str) -> &str {
    name.strip_prefix(HEADS).unwrap_or(name)
}

/// The first digits of a commit.
struct Brief(Id);

impl std::fmt::Display for Brief {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut hex = [0; 64];
        let all = format_into(&mut hex, format_args!("{}", self.0)).map_err(|_| std::fmt::Error)?;
        f.write_str(all.get(..SHOWN).unwrap_or(all))
    }
}

/// NAME[:TIP], with or without `refs/heads/`. A branch's name has no colon.
fn parse(spec: &str) -> Result<(stack::Name, Option<&str>), Failure> {
    let (name, tip) = match spec.split_once(':') {
        Some((name, tip)) => (name, Some(tip)),
        None => (spec, None),
    };
    let digit = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if name.is_empty() || tip.is_some_and(|t| t.len() < DIGITS || !t.bytes().all(digit)) {
        return Err(Failure::Usage);
    }
    let mut full = [0; 256];
    let name = if name.starts_with("refs/") {
        name
    } else {
        format_into(&mut full, format_args!("{HEADS}{name}")).map_err(|_| Failure::BadBranch)?
    };
    let name = stack::Name::copy(name).ok_or(Failure::BadBranch)?;
    Ok((name, tip))
}

fn names(tip: Id, start: Option<&str>) -> Result<bool, Failure> {
    let mut hex = [0; 64];
    let tip = schedule::hex(&mut hex, tip)?;
    Ok(start.is_none_or(|start| tip.starts_with(start)))
}

/// What a branch needs next to land by hand.
enum Step<'a> {
    Override,
    Approve(Pass, Pass),
    Land,
    /// The forge prepares it.
    Wait,
    /// Main has its commits.
    Nothing,
    /// It goes on this open PR.
    On(&'a str),
    No(&'static str),
}

/// What decides that.
#[derive(Clone, Copy)]
struct Look<'a> {
    draft: bool,
    disposition: &'static str,
    /// The open PR it goes on.
    below: Option<&'a str>,
    state: &'static str,
    blocked: Option<&'static str>,
    passes: (Pass, Pass),
}

impl<'a> Look<'a> {
    fn at(item: &'a Item, items: &[Item]) -> Self {
        let checks = item.prepared.as_ref().map(|p| &p.checks);
        Self {
            draft: is_draft(&item.name),
            disposition: item.disposition,
            below: item.below().filter(|b| items.iter().any(|i| i.name == *b)),
            state: item.state(),
            blocked: item.blocked,
            passes: (
                Pass::of(checks.map(|c| &c.full)),
                Pass::of(checks.and_then(|c| c.record.as_ref())),
            ),
        }
    }
}

fn next(look: Look<'_>) -> Step<'_> {
    match look.disposition {
        "changes" => return Step::No("changes were requested of this push"),
        "deferred" => return Step::No("this push was deferred"),
        "rejected" => return Step::No("this push was rejected"),
        _ if look.draft => {
            return Step::No("a draft does not land; push it without the draft/ prefix")
        }
        _ => {}
    }
    // Its candidate may be from before it came to sit there.
    if let Some(below) = look.below {
        return Step::On(below);
    }
    match look.state {
        "unprepared" | "stale" | "stacked" | "landed" => match look.blocked {
            None => Step::Wait,
            Some("empty") => Step::Nothing,
            Some("conflict") => Step::No("it conflicts with main; rebase it"),
            Some("nonlinear") => Step::No("its history is not linear; rebase it"),
            Some(_) => Step::No("a commit has headers that a replay cannot keep"),
        },
        "approved" => Step::Land,
        "overridden" => Step::Approve(Pass::NONE, Pass::NONE),
        "pass" => Step::Approve(look.passes.0, look.passes.1),
        state if review::OVERRIDABLE.contains(&state) => Step::Override,
        _ => Step::No("its state is unknown here"),
    }
}

/// Why one of `COMMANDS` does not go with what a branch needs next.
#[derive(Debug, PartialEq, Eq)]
enum No<'a> {
    Is(&'static str),
    On(&'a str),
    After(&'a str),
    Passed,
}

impl No<'_> {
    fn failure(self, admission: &impl Reservations) -> Result<Failure, Failure> {
        let named = |name| {
            td_alloc::string_in(admission, name).map_err(|_| Failure::from(refs::Error::Allocation))
        };
        Ok(match self {
            Self::Is(why) => stop(why),
            Self::On(name) => Failure::Unlandable(Stop::On(named(name)?)),
            Self::After(name) => Failure::Unlandable(Stop::After(named(name)?)),
            Self::Passed => Failure::ChecksPass,
        })
    }
}

/// None if the command can go on; `prepared` says that there is a candidate.
fn refusal<'a>(command: &str, step: &Step<'a>, prepared: bool) -> Option<No<'a>> {
    const NOT_YET: &str = "the forge has not prepared it yet; try again shortly";
    const NOTHING: &str = "main has its commits already";
    let standing = command == "land-when-ready";
    // Such an approval outlasts what holds the candidate up, and says itself
    // what it does not take.
    if standing && prepared {
        return None;
    }
    Some(match (command, step) {
        (_, Step::No(why)) => No::Is(why),
        (_, Step::Nothing) => No::Is(NOTHING),
        (_, Step::On(below)) if standing => No::After(below),
        (_, Step::On(below)) => No::On(below),
        (_, Step::Wait) if prepared => {
            No::Is("the forge has yet to prepare it on this main; try again shortly")
        }
        _ if !prepared => No::Is(NOT_YET),
        ("override-checks", Step::Override)
        | ("approve", Step::Approve(..))
        | ("land", Step::Land) => return None,
        ("override-checks", Step::Approve(full, _)) if *full != Pass::NONE => No::Passed,
        ("override-checks", Step::Approve(..)) => No::Is("its checks are overridden already"),
        ("override-checks" | "approve", _) if matches!(step, Step::Land) => {
            No::Is("it is approved already")
        }
        ("approve", _) => No::Is("its checks have neither passed nor been overridden"),
        _ => No::Is("it is not approved"),
    })
}

/// Whether the forge gets on with what a branch waits for. Pushes that come
/// later do not count, so for one main the wait ends.
struct Wait {
    main: Option<Id>,
    newest: u64,
    left: usize,
    sequence: u64,
    since: Instant,
}

impl Wait {
    fn new(now: Instant) -> Self {
        Self {
            main: None,
            newest: 0,
            left: 0,
            sequence: 0,
            since: now,
        }
    }

    /// `pushes` gives all open ones, by number, and whether each still has to
    /// be prepared; `sequence` counts the candidates of the one waited for.
    fn goes_on<I: Iterator<Item = (u64, bool)>>(
        &mut self,
        main: Id,
        pushes: impl Fn() -> I,
        sequence: u64,
        now: Instant,
    ) -> bool {
        let moved = self.main != Some(main);
        if moved {
            self.main = Some(main);
            self.newest = pushes().map(|(n, _)| n).max().unwrap_or(0);
        }
        let left = pushes()
            .filter(|&(n, open)| open && n <= self.newest)
            .count();
        if moved || left < self.left || sequence > self.sequence {
            (self.left, self.sequence, self.since) = (left, sequence, now);
        }
        self.patient(now)
    }

    fn patient(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) < PATIENCE
    }
}

/// How a push's branch ended, if it did: its last tip, and whether it landed.
pub(super) fn ended(
    db: &mut Db<'_>,
    name: &str,
    revision: u64,
) -> Result<Option<(Id, bool)>, Failure> {
    let (format, _) = current(db)?;
    let mut end = None;
    let args = [Arg::Value(Text(name)), Arg::Value(Uint(revision))];
    db.query("branch_ended", &args, |r| {
        let tip = Id::from_hex(format, text(&r, 1)?).ok_or_else(invalid)?;
        end = Some((tip, stack::flag(&r, 2)?));
        Ok(())
    })?;
    Ok(end)
}

/// The number of the newest push of a branch, open or not.
pub(super) fn newest(db: &mut Db<'_>, name: &str) -> Result<Option<u64>, Failure> {
    let mut revision = None;
    db.query("newest_push", &[Arg::Value(Text(name))], |r| {
        revision = Some(number(&r, 0)?);
        Ok(())
    })?;
    Ok(revision)
}

/// The push of a branch that is to land.
struct Wanted {
    name: stack::Name,
    revision: u64,
    tip: Id,
    landed: bool,
}

impl Wanted {
    fn find(db: &mut Db<'_>, queue: &Queue, spec: &str) -> Result<Self, Failure> {
        let (name, start) = parse(spec)?;
        let open = queue.items.iter().find(|i| i.name == name.as_str());
        let (revision, tip, landed) = match open {
            Some(item) => (item.revision, item.tip, false),
            None => {
                let revision = newest(db, name.as_str())?.ok_or(Failure::MissingBranch)?;
                match ended(db, name.as_str(), revision)? {
                    Some((tip, true)) => (revision, tip, true),
                    Some(_) => return Err(stop("its branch was deleted")),
                    None => return Err(stop("an operator replaced it; push it again")),
                }
            }
        };
        if !names(tip, start)? {
            return Err(Failure::Unlandable(if landed {
                Stop::Landed(tip)
            } else {
                Stop::Pushed(tip)
            }));
        }
        Ok(Self {
            name,
            revision,
            tip,
            landed,
        })
    }
}

/// Whether to look again: what a command found has changed since, or the
/// database did not answer. It may have done it even so.
fn again(e: &Failure) -> bool {
    let moved = matches!(
        e,
        Failure::Refs(refs::Error::Stale) | Failure::ChecksPass | Failure::Uncertain(_)
    );
    moved || unanswered(e)
}

/// Whether the database did not answer, as while the forge restarts, or did
/// nothing for want of room or time.
pub(super) fn unanswered(e: &Failure) -> bool {
    use td_db_client::client::Error;
    match e {
        Failure::Io(e) => e.kind() == io::ErrorKind::WouldBlock,
        Failure::Unreached(_) => true,
        Failure::Database(Error::Send(_) | Error::Receive(_)) => true,
        e => e.passing().is_some(),
    }
}

/// Says that a branch waits, at once and then every `TELL`.
struct Told(Option<Instant>);

impl Told {
    fn say(&mut self, out: &mut impl Write, name: &str, what: &str) -> Result<(), Failure> {
        let now = Instant::now();
        let due = |at| now.saturating_duration_since(at) >= TELL;
        if self.0.is_none_or(due) {
            let still = if self.0.is_some() { "still " } else { "" };
            writeln!(out, "{name}: {still}waiting {what}")?;
            out.flush()?;
            self.0 = Some(now);
        }
        Ok(())
    }
}

/// Take one branch to main. The outer failure is of the output.
fn bring(
    admission: &(impl Reservations + Sync),
    path: &Path,
    wanted: &mut Wanted,
    reason: &str,
    out: &mut impl Write,
) -> Result<Result<(), Failure>, Failure> {
    let name = short(wanted.name.as_str());
    let mut wait = Wait::new(Instant::now());
    let (mut told, mut warned) = (Told(None), false);
    let mut refused = None;
    loop {
        let look = queue::with(admission, path, queue::View::Blockers, |db, _| {
            ended(db, wanted.name.as_str(), wanted.revision)
        });
        let (queue, end) = match look {
            Ok(look) => look,
            Err(e) if again(&e) && wait.patient(Instant::now()) => {
                told.say(out, name, "for the forge's database")?;
                std::thread::sleep(LOOK);
                continue;
            }
            Err(e) => return Ok(Err(e)),
        };
        let found = queue
            .items
            .iter()
            .find(|i| i.name == wanted.name.as_str() && i.tip == wanted.tip);
        let Some(item) = found else {
            if end == Some((wanted.tip, true)) {
                writeln!(out, "{name}: landed meanwhile")?;
                return Ok(Ok(()));
            }
            let other = queue.items.iter().find(|i| i.name == wanted.name.as_str());
            return Ok(Err(match other {
                Some(item) => Failure::Unlandable(Stop::Pushed(item.tip)),
                None => stop("its branch was deleted or replaced"),
            }));
        };
        wanted.revision = item.revision;
        let step = next(Look::at(item, &queue.items));
        let done = match (&step, &item.prepared) {
            (Step::Nothing, _) => {
                writeln!(out, "{name}: main has its commits already")?;
                return Ok(Ok(()));
            }
            (Step::No(why), _) => return Ok(Err(stop(why))),
            (Step::On(below), _) => {
                return Ok(Err(No::On(below).failure(admission)?));
            }
            (Step::Wait, _) | (_, None) => {
                told.say(out, name, "until the forge has prepared it on main")?;
                let open = |i: &Item| i.prepares() || i.waits() || i.stack.is_none();
                let pushes = || queue.items.iter().map(|i| (i.revision, open(i)));
                if !wait.goes_on(queue.main, pushes, item.sequence, Instant::now()) {
                    return Ok(Err(stop(
                        "the forge prepared nothing for 10 minutes; its log says why",
                    )));
                }
                std::thread::sleep(LOOK);
                continue;
            }
            (_, Some(p)) => {
                // Nothing is decided once nobody reads this.
                if told.0.take().is_some() {
                    writeln!(out, "{name}: prepared as {}", Brief(p.result))?;
                }
                let who = match (item.gate.wait, item.gate.held) {
                    (true, _) => Some("a review asks to wait"),
                    (_, Some(opinion::Holder::Agent)) => Some("an agent holds it"),
                    (_, Some(opinion::Holder::Owner)) => Some("you asked for a fix"),
                    _ => None,
                };
                let after = "it was to land after an issue is closed";
                let after = item.gate.awaits.holds().then_some(after);
                if !warned {
                    for why in who.into_iter().chain(after) {
                        writeln!(out, "{name}: {why}; it lands all the same")?;
                        warned = true;
                    }
                }
                out.flush()?;
                act(admission, path, &step, p, reason).map(|()| p)
            }
        };
        match done {
            Ok(p) => {
                refused = None;
                match step {
                    Step::Override => writeln!(out, "{name}: checks overridden")?,
                    Step::Approve(..) => writeln!(out, "{name}: approved")?,
                    _ if p.through == item.tip => {
                        writeln!(out, "{name}: landed as {}", Brief(p.result))?;
                        return Ok(Ok(()));
                    }
                    _ => writeln!(out, "{name}: its first commits landed")?,
                }
                out.flush()?;
            }
            // Another one of this may be at work, or main moved.
            Err(e) => {
                let at = item.prepared.as_ref().map(|p| (p.ticket, p.state));
                if !again(&e) || refused == at {
                    return Ok(Err(e));
                }
                refused = at;
                std::thread::sleep(LOOK);
            }
        }
    }
}

/// One decision, in the transaction and under the guards it always has.
fn act(
    admission: &(impl Reservations + Sync),
    path: &Path,
    step: &Step<'_>,
    p: &queue::Prepared,
    reason: &str,
) -> Result<(), Failure> {
    let mut hex = [0; 64];
    let result = schedule::hex(&mut hex, p.result)?;
    match *step {
        Step::Override => overrides::waive(path, &p.ticket, result, reason),
        Step::Approve(full, record) => approve(admission, path, &p.ticket, result, full, record),
        Step::Land => land::run(
            admission,
            path,
            &p.ticket,
            result,
            land::Intent::Approved(None),
        ),
        _ => Err(invalid().into()),
    }
}

/// `land-now REPO NAME[:TIP]... -- REASON...`
pub(super) fn land_now(
    admission: &(impl Reservations + Sync),
    path: &Path,
    args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let short_of = |_| Failure::from(refs::Error::Allocation);
    let mut args = args;
    let mut specs = Vec::new();
    loop {
        let word = args.next().ok_or(Failure::Usage)?;
        if word == "--" {
            break;
        }
        parse(arg(&word)?)?;
        td_alloc::push_in(admission, &mut specs, word).map_err(short_of)?;
    }
    let mut buf = [0; overrides::REASON];
    let reason = overrides::joined(args, &mut buf)?;
    if specs.is_empty() {
        return Err(Failure::Usage);
    }
    // A wrong name or push is found before anything lands.
    let mut list: Vec<Wanted> = Vec::new();
    let (_, wrong) = queue::with(admission, path, queue::View::Plain, |db, queue| {
        for spec in &specs {
            let found = Wanted::find(db, queue, arg(spec)?).and_then(|w| {
                let twice = list.iter().any(|o| o.name.as_str() == w.name.as_str());
                (!twice).then_some(w).ok_or(stop("it is named twice"))
            });
            match found {
                Ok(w) => td_alloc::push_in(admission, &mut list, w).map_err(short_of)?,
                Err(e @ (Failure::Unlandable(_) | Failure::MissingBranch)) => {
                    return Ok(Some((spec, e)))
                }
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    })?;
    if let Some((spec, e)) = wrong {
        write!(out, "{}: ", arg(spec)?)?;
        crate::report(&e, &mut out)?;
        out.flush()?;
        return Err(Failure::Review("nothing was landed"));
    }
    for w in &list {
        let how = if w.landed {
            "landed already"
        } else {
            "to land"
        };
        writeln!(out, "{}: {how}, {}", short(w.name.as_str()), Brief(w.tip))?;
    }
    out.flush()?;
    let one = list.len() == 1;
    let mut left = list.iter_mut().filter(|w| !w.landed);
    while let Some(w) = left.next() {
        if let Err(e) = bring(admission, path, w, reason, &mut out)? {
            if one && e.passing().is_some() {
                return Err(e);
            }
            write!(out, "{}: stopped: ", short(w.name.as_str()))?;
            crate::report(&e, &mut out)?;
            for w in left {
                writeln!(out, "{}: not tried", short(w.name.as_str()))?;
            }
            out.flush()?;
            return Err(Failure::Review(
                "not all landed; the same command goes on from here",
            ));
        }
        out.flush()?;
    }
    Ok(())
}

/// One of `COMMANDS` on the current candidate of NAME[:TIP].
pub(super) fn decide(
    admission: &(impl Reservations + Sync),
    path: &Path,
    command: &str,
    spec: &str,
    reason: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (name, start) = parse(spec)?;
    let queue = queue::select(admission, path, queue::View::Blockers)?;
    let item = queue.items.iter().find(|i| i.name == name.as_str());
    let item = item.ok_or(Failure::MissingBranch)?;
    if !names(item.tip, start)? {
        return Err(Failure::Unlandable(Stop::Pushed(item.tip)));
    }
    let step = next(Look::at(item, &queue.items));
    if let Some(no) = refusal(command, &step, item.prepared.is_some()) {
        return Err(no.failure(admission)?);
    }
    let p = item.prepared.as_ref().ok_or_else(invalid)?;
    let done = if command == "land-when-ready" {
        let mut hex = [0; 64];
        let result = schedule::hex(&mut hex, p.result)?;
        standing::consent(admission, path, &p.ticket, result)?;
        "approved to land when ready"
    } else {
        act(admission, path, &step, p, reason)?;
        match step {
            Step::Override => "checks overridden",
            Step::Approve(..) => "approved",
            _ => "landed",
        }
    };
    writeln!(out, "{}: {done}, {}", short(name.as_str()), Brief(item.tip))?;
    Ok(out.flush()?)
}

/// `land-when-ready REPO NAME[:TIP]...`, or `--all` for every PR that has the
/// queue's button now. One alone is any other decision by name.
pub(super) fn stand(
    admission: &(impl Reservations + Sync),
    path: &Path,
    args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let short_of = |_| Failure::from(refs::Error::Allocation);
    let mut specs = Vec::new();
    for word in args {
        td_alloc::push_in(admission, &mut specs, word).map_err(short_of)?;
    }
    let all = specs.iter().any(|s| s == "--all");
    match specs.as_slice() {
        [_] if all => {}
        [one] => return decide(admission, path, "land-when-ready", arg(one)?, "", out),
        _ if all => return Err(Failure::Usage),
        specs => {
            for spec in specs {
                parse(arg(spec)?)?;
            }
        }
    }
    let queue = queue::select(admission, path, queue::View::Blockers)?;
    let mut failed = false;
    let mut list: Vec<&Item> = Vec::new();
    if all {
        let (_, marks) = standing::marks(admission, path, &queue.items)?;
        list = review::lacking(admission, &queue.items, &marks)?;
        for item in &list {
            writeln!(
                out,
                "{}: to approve, {}",
                short(&item.name),
                Brief(item.tip)
            )?;
        }
        if list.is_empty() {
            writeln!(out, "no PR needs an approval")?;
        }
    } else {
        for spec in &specs {
            let spec = arg(spec)?;
            match takes(admission, &queue, spec)? {
                // Named twice, it is approved once.
                Ok(item) if list.iter().any(|i| i.name == item.name) => {}
                Ok(item) => td_alloc::push_in(admission, &mut list, item).map_err(short_of)?,
                Err(e) => {
                    failed = true;
                    unapproved(&mut out, spec, &e)?;
                }
            }
        }
        list.sort_unstable_by_key(|item| item.line());
    }
    // Nothing is approved that could not be shown.
    out.flush()?;
    // Each would wait as long as the first for the same room.
    let mut waited = None;
    for item in list {
        let name = short(&item.name);
        if let Some(why) = waited {
            writeln!(out, "{name}: not tried: {why}")?;
            continue;
        }
        let p = item.prepared.as_ref().ok_or_else(invalid)?;
        let mut hex = [0; 64];
        let result = schedule::hex(&mut hex, p.result)?;
        match standing::consent(admission, path, &p.ticket, result) {
            Ok(stood) => {
                let done = if stood {
                    "was approved before"
                } else {
                    "approved to land when ready"
                };
                writeln!(out, "{name}: {done}, {}", Brief(item.tip))?;
            }
            Err(e) => {
                failed = true;
                waited = e.passing();
                unapproved(&mut out, name, &e)?;
            }
        }
        out.flush()?;
    }
    if failed {
        return Err(Failure::Review("not all were approved"));
    }
    Ok(())
}

fn unapproved(out: &mut impl Write, name: &str, why: &Failure) -> Result<(), Failure> {
    write!(out, "{name}: not approved: ")?;
    Ok(crate::report(why, out)?)
}

/// `accept-review REPO NAME[:TIP]... [-- REASON...]`, with the reason else on
/// standard input, or `unaccept-review REPO NAME[:TIP]...`.
pub(super) fn accept(
    admission: &impl Reservations,
    path: &Path,
    command: &str,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let accepts = command == "accept-review";
    let mut specs = Vec::new();
    let mut worded = false;
    for word in args.by_ref() {
        if accepts && word == "--" {
            worded = true;
            break;
        }
        parse(arg(&word)?)?;
        td_alloc::push_in(admission, &mut specs, word)
            .map_err(|_| Failure::from(refs::Error::Allocation))?;
    }
    if specs.is_empty() {
        return Err(Failure::Usage);
    }
    let mut buf = [0; overrides::REASON];
    let mut said = Vec::new();
    let reason = if worded {
        overrides::joined(args, &mut buf)?.as_bytes()
    } else {
        if accepts {
            said = opinion::said(admission, io::stdin().lock())?;
        }
        said.as_slice()
    };
    if accepts && reason.is_empty() {
        return Err(Failure::Review(
            "accept-review needs a reason, after -- or on standard input",
        ));
    }
    let mut failed = false;
    // Each would wait as long as the first for the same store.
    let mut waited = None;
    for spec in &specs {
        let (name, start) = parse(arg(spec)?)?;
        let shown = short(name.as_str());
        if let Some(why) = waited {
            writeln!(out, "{shown}: not tried: {why}")?;
            continue;
        }
        let done = push(name.as_str(), start).and_then(|(revision, tip)| {
            let actor = overrides::CLI_ACTOR;
            if accepts {
                let seen = opinion::accept::Seen {
                    revision,
                    page: None,
                };
                opinion::accept::accept(admission, path, actor, (name.as_str(), seen), reason)?;
            } else {
                opinion::accept::take_back(path, actor, name.as_str(), Some(revision))?;
            }
            Ok(tip)
        });
        match done {
            Ok(tip) if accepts => {
                write!(
                    out,
                    "{shown}: accepted despite its review, {}: it lands once its full check passes",
                    Brief(tip)
                )?;
                let (approved, held) = connect(|db| {
                    db.snapshot(|db| {
                        let approved = standing::of_branch(admission, db, name.as_str())?;
                        let push = newest(db, name.as_str())?.ok_or(Failure::MissingBranch)?;
                        Ok((approved.is_some(), opinion::remarks::is_held(db, push)?))
                    })
                })
                // It is done, so nothing here may say that it is not.
                .unwrap_or((true, false));
                if !approved {
                    write!(out, " and you approve it: land-when-ready {shown}")?;
                }
                if held {
                    write!(out, "; a hold still keeps it: lift-hold {shown}")?;
                }
                writeln!(out)?;
            }
            Ok(tip) => writeln!(
                out,
                "{shown}: no longer accepted, {}: its review asks for a fix",
                Brief(tip)
            )?,
            // One alone is as any other command.
            Err(e) if specs.len() == 1 && e.passing().is_some() => return Err(e),
            Err(e) => {
                failed = true;
                waited = e.passing();
                let what = if accepts { "accepted" } else { "changed" };
                write!(out, "{shown}: not {what}: ")?;
                crate::report(&e, &mut out)?;
            }
        }
        out.flush()?;
    }
    if failed {
        return Err(Failure::Review(if accepts {
            "not all were accepted"
        } else {
            "not all were changed"
        }));
    }
    Ok(())
}

/// The open push of a branch, whose commit begins with `start`.
fn push(name: &str, start: Option<&str>) -> Result<(u64, Id), Failure> {
    connect(|db| {
        db.snapshot(|db| {
            let open = opinion::remarks::newest_open(db, name)?;
            let revision = open.ok_or(stop("it has no open push"))?;
            let (format, _) = current(db)?;
            let mut tip = None;
            db.query("newest_push", &[Arg::Value(Text(name))], |r| {
                tip = Id::from_hex(format, text(&r, 1)?);
                Ok(())
            })?;
            let tip = tip.ok_or_else(invalid)?;
            match names(tip, start)? {
                true => Ok((revision, tip)),
                false => Err(Failure::Unlandable(Stop::Pushed(tip))),
            }
        })
    })
}

/// The open PR of NAME[:TIP], if it takes a standing approval. The outer
/// failure is not the PR's.
fn takes<'a>(
    admission: &impl Reservations,
    queue: &'a Queue,
    spec: &str,
) -> Result<Result<&'a Item, Failure>, Failure> {
    let (name, start) = parse(spec)?;
    let Some(item) = queue.items.iter().find(|i| i.name == name.as_str()) else {
        return Ok(Err(Failure::MissingBranch));
    };
    if !names(item.tip, start)? {
        return Ok(Err(Failure::Unlandable(Stop::Pushed(item.tip))));
    }
    let step = next(Look::at(item, &queue.items));
    match refusal("land-when-ready", &step, item.prepared.is_some()) {
        Some(no) => Ok(Err(no.failure(admission)?)),
        None => Ok(Ok(item)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_branch_and_may_name_its_push() {
        let read = |s| parse(s).ok().map(|(n, t)| (n.as_str().to_owned(), t));
        let named = |n: &str, t| Some((n.to_owned(), t));
        assert_eq!(read("work/a"), named("refs/heads/work/a", None));
        assert_eq!(read("refs/heads/work/a"), named("refs/heads/work/a", None));
        let short = Some("0123abc");
        assert_eq!(read("a:0123abc"), named("refs/heads/a", short));
        let long = "b".repeat(201);
        for bad in [
            "",
            ":0123abc",
            "a:",
            "a:0123ab",
            "a:0123ABC",
            "a:0123abg",
            &long,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let tip = Id::from_hex(Format::Sha1, &"0123abcdef".repeat(4)).unwrap();
        for (start, is) in [
            (None, true),
            (Some("0123abc"), true),
            (Some("123abcd"), false),
        ] {
            assert_eq!(names(tip, start).ok(), Some(is), "{start:?}");
        }
        assert_eq!(Brief(tip).to_string(), "0123abcdef01");
    }

    /// Each state a branch can be in, with and without a candidate, and what
    /// each command says of it; `None` is that it goes on.
    #[test]
    fn every_command_gives_the_reason_that_holds() {
        type Said = Option<No<'static>>;
        let is = |why| Some(No::Is(why));
        let pass = Pass {
            attempt: 1,
            evidence: [1; 32],
        };
        let base = Look {
            draft: false,
            disposition: "pending",
            below: None,
            state: "unprepared",
            blocked: None,
            passes: (pass, Pass::NONE),
        };
        let at = |state| Look { state, ..base };
        // In the order of `COMMANDS`.
        let check = |look: Look<'static>, prepared: bool, want: [Said; 4]| {
            let said = COMMANDS
                .iter()
                .map(|command| refusal(command, &next(look), prepared));
            let what = (look.state, look.disposition, look.blocked, look.below);
            assert!(said.eq(want), "{what:?} {prepared}");
        };
        let same = |why| [is(why), is(why), is(why), is(why)];
        // With a candidate, `land-when-ready` is for the approval to judge.
        let decided = |why| [is(why), is(why), is(why), None];

        let draft = Look {
            draft: true,
            state: "draft",
            ..base
        };
        let why = "a draft does not land; push it without the draft/ prefix";
        check(draft, false, same(why));
        for (disposition, why) in [
            ("changes", "changes were requested of this push"),
            ("deferred", "this push was deferred"),
            ("rejected", "this push was rejected"),
        ] {
            let closed = |state| Look {
                disposition,
                ..at(state)
            };
            check(closed("unprepared"), false, same(why));
            for state in ["stale", "stacked", "pass", "approved"] {
                check(closed(state), true, decided(why));
            }
        }
        for (blocked, why) in [
            ("conflict", "it conflicts with main; rebase it"),
            ("nonlinear", "its history is not linear; rebase it"),
            ("headers", "a commit has headers that a replay cannot keep"),
            ("empty", "main has its commits already"),
        ] {
            let held = |state| Look {
                blocked: Some(blocked),
                ..at(state)
            };
            check(held("unprepared"), false, same(why));
            for state in ["stale", "landed", "stacked"] {
                check(held(state), true, decided(why));
            }
        }
        // On an open PR, whatever its own candidate is.
        let on = |state| Look {
            below: Some("refs/heads/b"),
            ..at(state)
        };
        let below = || Some(No::On("refs/heads/b"));
        let after = Some(No::After("refs/heads/b"));
        check(on("unprepared"), false, [below(), below(), below(), after]);
        for state in ["stacked", "stale", "pass", "unchecked", "approved"] {
            check(on(state), true, [below(), below(), below(), None]);
        }
        let yet = "the forge has not prepared it yet; try again shortly";
        check(at("unprepared"), false, same(yet));
        let main = "the forge has yet to prepare it on this main; try again shortly";
        for state in ["stale", "stacked", "landed"] {
            check(at(state), true, decided(main));
        }
        let unpassed = "its checks have neither passed nor been overridden";
        let unapproved = || is("it is not approved");
        for state in review::OVERRIDABLE {
            check(at(state), true, [is(unpassed), None, unapproved(), None]);
        }
        let passed = [None, Some(No::Passed), unapproved(), None];
        check(at("pass"), true, passed);
        let waived = is("its checks are overridden already");
        check(at("overridden"), true, [None, waived, unapproved(), None]);
        let already = || is("it is approved already");
        check(at("approved"), true, [already(), already(), None, None]);
    }

    #[test]
    fn a_wait_says_so_at_once_and_then_now_and_again() {
        let mut told = Told(None);
        let mut out = Vec::new();
        for _ in 0..3 {
            told.say(&mut out, "a", "for b").ok().unwrap();
        }
        assert_eq!(out, b"a: waiting for b\n");
        told.0 = Instant::now().checked_sub(TELL);
        told.say(&mut out, "a", "for b").ok().unwrap();
        told.say(&mut out, "a", "for b").ok().unwrap();
        assert_eq!(out, b"a: waiting for b\na: still waiting for b\n");
    }

    #[test]
    fn a_wait_ends_once_the_forge_gets_no_further() {
        let id = |c: &str| Id::from_hex(Format::Sha1, &c.repeat(40)).unwrap();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut w = Wait::new(start);
        let open = |list: &'static [(u64, bool)]| move || list.iter().copied();
        let two = &[(3, true), (4, true)];
        assert!(w.goes_on(id("a"), open(two), 1, start));
        assert!(w.goes_on(id("a"), open(two), 1, at(599)));
        // One was prepared, so the time starts again.
        let one = &[(3, false), (4, true)];
        assert!(w.goes_on(id("a"), open(one), 1, at(599)));
        // Later pushes and their candidates are no progress.
        let more = &[(4, true), (5, true), (6, false)];
        assert!(w.goes_on(id("a"), open(more), 1, at(1198)));
        assert!(!w.goes_on(id("a"), open(more), 1, at(1199)));
        // Another candidate of its own is, and so is another main.
        assert!(w.goes_on(id("a"), open(more), 2, at(1199)));
        assert!(!w.goes_on(id("a"), open(more), 2, at(1799)));
        assert!(w.goes_on(id("b"), open(more), 2, at(1799)));
    }

    #[test]
    fn only_a_change_or_a_lost_answer_is_looked_at_again() {
        use td_db_client::client::{Error, Refusal};
        use td_db_client::wire::AbortReason;
        for e in [
            refs::Error::Stale.into(),
            Failure::ChecksPass,
            io::Error::from(io::ErrorKind::WouldBlock).into(),
            Failure::Unreached(io::ErrorKind::NotFound.into()),
            Failure::Database(Error::Aborted(AbortReason::Space)),
            Failure::Database(Error::Refused(Refusal::Busy)),
        ] {
            assert!(again(&e));
        }
        for e in [
            Failure::MergeUnchecked,
            Failure::CandidateMismatch,
            Failure::Database(Error::Aborted(AbortReason::Budget)),
            io::Error::from(io::ErrorKind::BrokenPipe).into(),
        ] {
            assert!(!again(&e));
        }
    }
}
