//! Only the trusted operator can claim or attest check work.
use super::*;
use order::Kind;
use std::time::Instant;
mod bridge;
pub(super) use bridge::collect;
pub(crate) mod managed;
mod pull;
pub(crate) mod ready;
mod retry;
pub(crate) use pull::worker;
pub(super) use pull::{Inquiry, Standing};

// Automatic claims of a key stop after this many lost attempts, the
// lost_count query's limit.
pub(super) const LOST_RETRIES: u64 = 2;

struct Retry {
    ticket: [u8; 32],
    job: [u8; 32],
    state: &'static str,
}

impl Retry {
    fn parse(ticket: &str, job: &str, state: &str) -> Result<Self, Failure> {
        Ok(Self {
            ticket: checks::digest(ticket)?,
            job: checks::digest(job)?,
            state: match state {
                "running" => "running",
                "fail" => "fail",
                "canceled" => "canceled",
                _ => return Err(Failure::Usage),
            },
        })
    }
}

struct Job<'a> {
    attempt: u64,
    prior: [u8; 32],
    expected: &'static str,
    id: [u8; 32],
    queue: &'a queue::Queue,
    item: &'a queue::Item,
    prepared: &'a queue::Prepared,
    prerequisite: Option<Pass>,
    exact: Option<&'a standing::Wanted>,
    // The branch is the last of a group, which is checked as a whole.
    group: Option<&'a group::Formed>,
    // `retry-check` put it back.
    asked: bool,
    // The run that failed, if this is the second one the forge gives it.
    first: Option<second::First>,
    // Its one second run was given before, or is now.
    seconded: bool,
    // Whether the worker is told of that run.
    told: bool,
    // The worker understands a single-branch second run.
    compare: bool,
}

impl Job<'_> {
    fn stage(&self) -> &'static str {
        if self.prerequisite.is_some() {
            "record"
        } else {
            "full"
        }
    }

    fn context(&self) -> &[u8; 32] {
        if self.prerequisite.is_some() {
            &self.prepared.ticket
        } else if let Some(exact) = self.exact {
            &exact.key
        } else {
            &self.prepared.context
        }
    }

    fn start(
        &self,
        admission: &impl Reservations,
        path: &Path,
        slot: Option<&pool::Slot<'_>>,
    ) -> Result<bool, Failure> {
        let opening = match self.group {
            Some(group) if !group.open => {
                Some(group.opening(admission, self.queue.policy.version)?)
            }
            _ => None,
        };
        let full = self.prerequisite.unwrap_or(Pass {
            attempt: 0,
            evidence: [0; 32],
        });
        connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            let epoch = db.ready.store_epoch;
            if db.ready.store_id != self.queue.ready.store_id
                || epoch != self.queue.ready.store_epoch
            {
                return Err(io::Error::other("check queue store changed").into());
            }
            let args = &[
                Arg::Value(Bytes(&self.id)),
                Arg::Value(Bytes(&self.prepared.ticket)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Bytes(&self.queue.policy.suite)),
                Arg::Value(Text(self.stage())),
                Arg::Value(Bytes(self.context())),
                Arg::Value(Uint(full.attempt)),
                Arg::Value(Bytes(&full.evidence)),
                Arg::Value(Uint(self.attempt - 1)),
                Arg::Value(Bytes(&self.prior)),
                Arg::Value(Text(self.expected)),
                Arg::Value(Bytes(self.exact.map_or(&[0; 32], |e| &e.consent))),
            ];
            let claim = CallIn {
                statement: db.statement("claim_check")?,
                args,
            };
            let mut calls = Vec::new();
            if let Some(opening) = &opening {
                opening.calls(admission, db, &mut calls)?;
            }
            td_alloc::push_in(admission, &mut calls, claim).map_err(|_| refs::Error::Allocation)?;
            if let Some(slot) = slot {
                let root = directory(path)?;
                root.lock()?;
                // Under the lock that `restart::tell` looks for jobs under.
                if self.prerequisite.is_none() && !slot.light() && restart::held() {
                    return Ok(false);
                }
                slot.assign(
                    admission,
                    db,
                    &root,
                    &self.id,
                    pool::eligible(
                        self.asked || self.prior != [0; 32],
                        self.prepared.prepared_ms,
                        match &self.first {
                            Some(first) => Some(first.finished_ms),
                            None => self
                                .prerequisite
                                .map(|_| self.prepared.checks.full.finished_ms),
                        },
                    ),
                    calls,
                )
            } else if db.txn(&calls)? {
                Ok(true)
            } else {
                Err(refs::Error::Stale.into())
            }
        })
    }

    fn write(&self, mut out: impl Write) -> io::Result<()> {
        let p = self.prepared;
        let (result, tree) = self
            .group
            .map_or((p.result, p.tree), |g| (g.result, g.tree));
        let policy = &self.queue.policy;
        write!(
            out,
            "{} {} {} {} {}:{} {} {} {} {} {} {} {} {} {} ",
            Id::Sha256(self.id),
            self.stage(),
            Id::Sha256(p.ticket),
            self.item.name,
            self.item.revision,
            self.item.tip,
            p.source,
            p.through,
            self.queue.main,
            result,
            tree,
            policy.scope.name(),
            Id::Sha256(policy.suite),
            Id::Sha256(*self.context()),
            self.attempt
        )?;
        let first = self.first.as_ref().filter(|_| self.told);
        let first = first.map(|f| (f.attempt, f.evidence));
        let alone = if first.is_some() && self.compare && self.group.is_none() {
            " alone"
        } else {
            ""
        };
        match first.or(self.prerequisite.map(|p| (p.attempt, p.evidence))) {
            None => writeln!(out, "0 -")?,
            Some((attempt, evidence)) => {
                writeln!(out, "{attempt} {}{alone}", Id::Sha256(evidence))?
            }
        }
        out.flush()
    }
}

enum Route<'a> {
    Program(&'a [OsString]),
    Worker(&'a [u8], Option<ready::Transfer>),
}

/// What the worker of a slot understands.
#[derive(Clone, Copy)]
struct Peer {
    /// Whole reports, not verdicts.
    proven: bool,
    /// What a second run is.
    second: bool,
    compare: bool,
}

enum Dispatch<'a> {
    Print,
    Offer,
    Pool(&'a pool::Slot<'a>, Peer),
    One(&'a [OsString]),
    AllFull(&'a [OsString]),
    AllRecords(&'a [OsString]),
    AllExact(&'a [OsString]),
}

/// Whether a check that could not be handed out is no fault of the push or
/// this machine's copy of it, so that no other can be either.
pub(super) fn fatal(failure: &Failure) -> bool {
    matches!(
        failure,
        Failure::Unreached(_) | Failure::Database(_) | Failure::Uncertain(_)
    )
}

fn skipped(topic: &str, failure: &Failure) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "td-forge: no check of {topic} for now: ");
    let _ = crate::report(failure, &mut err);
}

/// What an endpoint remembers from one look for work to the next.
#[derive(Default)]
struct Seen {
    retries: standing::Retries,
    documents: light::Documents,
    /// The refs that `schedule::prepare` last placed the stacks for.
    stacks: Option<u64>,
    patience: order::Patience,
}

/// What the line's branches are checked for at once, by the ID no ticket has.
const GROUP: &[u8; 32] = &[0; 32];

/// Hand out the next check, or with `All` each one. `Seen` keeps those
/// that could not be from holding up the others (DESIGN.md, "The order of
/// checks").
fn claim(
    admission: &(impl Reservations + Sync),
    path: &Path,
    suite: &[u8; 32],
    retry: Option<&Retry>,
    dispatch: Dispatch<'_>,
    Seen {
        retries,
        documents,
        patience,
        ..
    }: &mut Seen,
    mut out: impl Write,
) -> Result<(), Failure> {
    let order::Look {
        queue,
        marks,
        allowed,
        plan,
        paused: _,
    } = match retry {
        None => order::Look::new(admission, path)?,
        Some(retry) => order::Look::again(admission, path, &retry.ticket)?,
    };
    if &queue.policy.suite != suite {
        return Err(refs::Error::Stale.into());
    }
    // `claim-check` prints a job whose commits the operator then fetches by
    // ticket, which does not give a group's.
    let light = matches!(dispatch, Dispatch::Pool(slot, _) if slot.light());
    let grouping = matches!(
        dispatch,
        Dispatch::Pool(..) | Dispatch::Offer | Dispatch::One(_)
    );
    // Only an endpoint asks again, and so can tell when it is enough. A small
    // slot keeps the line back no longer than what that waits for.
    let settling = match dispatch {
        Dispatch::Pool(..) if light => plan.settling,
        Dispatch::Pool(..) => plan.moments(|t| documents.only(admission, path, t))?,
        _ => false,
    };
    let before = *patience;
    let settling = patience.waits(settling, queue.main, Instant::now());
    // It would cut a full check off. Those of a small slot take seconds.
    let mut settling = settling || !light && restart::held();
    // The next look sees how the line is by then.
    let look_again = |patience: &mut order::Patience| {
        *patience = before;
        matches!(dispatch, Dispatch::Pool(..)) && patience.waits(true, queue.main, Instant::now())
    };
    let mut marks = Some(marks);
    let mut wait = false;
    let (mut formed, mut packed) = (None, None);
    let mut wanted = Vec::new();
    let mut unable = None;
    for step in &plan.steps {
        let due = step.kind != Kind::Record;
        if settling && due {
            continue;
        }
        if light && due {
            let item = queue.items.get(step.item);
            let ticket = item.and_then(|i| Some(i.prepared.as_ref()?.ticket));
            let Some(ticket) = ticket.filter(|_| !plan.waits(step)) else {
                continue;
            };
            if !documents.only(admission, path, &ticket)? {
                continue;
            }
        }
        // Only once the line's turn has come.
        let now = retry.is_some() || (allowed && due && step.lined);
        if let Some(marks) = marks.take_if(|_| now) {
            if retry.is_none() {
                let grouping = grouping && !light && !retries.waits(GROUP, GROUP, Instant::now());
                let next = match group::next(admission, path, &queue, &marks, grouping) {
                    Err(e) if !fatal(&e) && !stale(&e) => {
                        retries.failed(admission, GROUP, GROUP, Instant::now());
                        skipped("several branches together", &e);
                        group::Next::default()
                    }
                    next => next?,
                };
                (formed, packed) = next.group.unzip();
                // If it is not claimed, another caller was first or the
                // line changed: a check of one's own is no substitute.
                wait = next.wait || formed.is_some();
                // One that puts no group together waits for an open one, not
                // for a change.
                if grouping && plan.moved(next.wait) {
                    settling |= look_again(patience);
                }
            }
            if allowed {
                wanted = standing::wanted(admission, marks)?;
            }
        }
        let group = formed.as_ref().filter(|_| packed.is_some());
        if wait && step.lined && due && group.is_none() {
            continue;
        }
        let holds = |item: &&queue::Item| {
            let ticket = item.prepared.as_ref().map(|p| p.ticket);
            group.is_some_and(|g| ticket == Some(g.wanted.ticket))
        };
        // The last of a group stands for all of it.
        let item = match group {
            Some(_) => queue.items.iter().find(holds),
            None => queue.items.get(step.item),
        };
        let Some((item, prepared)) = item.and_then(|i| Some((i, i.prepared.as_ref()?))) else {
            continue;
        };
        let checks = &prepared.checks;
        let exact = match (group, step.kind) {
            (Some(group), _) => Some(&group.wanted),
            (None, Kind::Exact) => {
                let Some(exact) = wanted.iter().find(|w| w.ticket == prepared.ticket) else {
                    continue;
                };
                Some(exact)
            }
            (None, _) => None,
        };
        let (selected, prerequisite) = match (exact, step.kind, &checks.record) {
            (Some(exact), ..) => (&exact.check, None),
            (None, Kind::Record, Some(record)) if checks.full.state == "pass" => (
                record,
                Some(Pass {
                    attempt: checks.full.attempt,
                    evidence: checks.full.evidence.ok_or_else(invalid)?,
                }),
            ),
            (None, Kind::Record, _) => continue,
            (None, ..) => (&checks.full, None),
        };
        let expected = selected.stored();
        if retry.is_some_and(|r| expected != r.state) {
            continue;
        }
        let program = match dispatch {
            Dispatch::Print | Dispatch::Offer | Dispatch::Pool(..) => None,
            Dispatch::One(argv) => Some(argv),
            Dispatch::AllFull(argv) if step.kind == Kind::Full => Some(argv),
            Dispatch::AllRecords(argv) if step.kind == Kind::Record => Some(argv),
            Dispatch::AllExact(argv) if step.kind == Kind::Exact => Some(argv),
            _ => continue,
        };
        let ticket = &prepared.ticket;
        if group.is_none() && retry.is_none() && retries.waits(ticket, ticket, Instant::now()) {
            continue;
        }
        let mut id = [0; 32];
        td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("job ID"))?;
        // A retry is a person's: it runs everything and is no second run.
        let first = match exact.map_or(&prepared.context, |e| &e.key) {
            key if selected.second && retry.is_none() && prerequisite.is_none() => {
                connect(|db| second::First::read(admission, db, item.revision, key))?
            }
            _ => None,
        };
        let job = Job {
            attempt: selected.attempt.checked_add(1).ok_or_else(invalid)?,
            prior: retry.map_or([0; 32], |r| r.job),
            asked: selected.asked,
            expected,
            id,
            queue: &queue,
            item,
            prepared,
            prerequisite,
            exact,
            group,
            first,
            seconded: selected.second,
            told: matches!(dispatch, Dispatch::Pool(_, peer) if peer.second),
            compare: matches!(dispatch, Dispatch::Pool(_, peer) if peer.compare),
        };
        let mut buf = [0; pull::HEADER];
        let input = if matches!(dispatch, Dispatch::Print) {
            None
        } else {
            let packed = packed.take();
            let proven = matches!(dispatch, Dispatch::Pool(_, peer) if peer.proven);
            match input(admission, path, &job, program, proven, packed, &mut buf) {
                Ok(Some(input)) => Some(input),
                Ok(None) => {
                    settling |= group.is_some() && look_again(patience);
                    continue;
                }
                Err(e) if stale(&e) => {
                    settling |= group.is_some() && look_again(patience);
                    continue;
                }
                Err(e) if fatal(&e) || retry.is_some() => return Err(e),
                // It waits, and no other for it.
                Err(e) => {
                    if group.is_none() && large::is(&e) {
                        notes::LARGE.set(path, ticket)?;
                    }
                    let key = group.map_or(ticket, |_| GROUP);
                    retries.failed(admission, key, key, Instant::now());
                    skipped(&item.name, &e);
                    unable = unable.or(Some(e));
                    continue;
                }
            }
        };
        let slot = if let Dispatch::Pool(slot, _) = dispatch {
            slot.waiting(path)?;
            pull::ping(&mut out)?;
            Some(slot)
        } else {
            None
        };
        match job.start(admission, path, slot) {
            Ok(false) => return Ok(()),
            Ok(true) => {
                let Some((program, bundle)) = input else {
                    return job.write(out).map_err(Failure::CheckStarted);
                };
                let program = match program {
                    Route::Program(p) => p,
                    Route::Worker(header, transfer) => {
                        let marker = slot.map(pool::Slot::marker);
                        return pull::offer(
                            admission, path, job, header, bundle, transfer, marker, out,
                        );
                    }
                };
                let result = bridge::dispatch(path, program, job, bundle, &mut out);
                if matches!(dispatch, Dispatch::One(_)) {
                    return result;
                }
                match result {
                    Ok(()) | Err(Failure::Refs(refs::Error::Stale)) => (),
                    Err(e) => return Err(e),
                }
            }
            Err(Failure::Refs(refs::Error::Stale)) if slot.is_some() => break,
            Err(Failure::Refs(refs::Error::Stale)) => continue,
            Err(e) => return Err(e),
        }
    }
    if retry.is_some() {
        return Err(refs::Error::Stale.into());
    }
    match (dispatch, unable) {
        // The operator asked for one.
        (Dispatch::One(_), Some(e)) => return Err(e),
        (Dispatch::Offer, _) => pull::idle(out)?,
        _ => {}
    }
    Ok(())
}

fn stale(failure: &Failure) -> bool {
    matches!(failure, Failure::Refs(refs::Error::Stale))
}

/// What the check of a job reads. `None` if the push changed meanwhile.
fn input<'a>(
    admission: &(impl Reservations + Sync),
    path: &Path,
    job: &Job<'_>,
    program: Option<&'a [OsString]>,
    proven: bool,
    packed: Option<Vec<u8>>,
    buf: &'a mut [u8; pull::HEADER],
) -> Result<Option<(Route<'a>, Vec<u8>)>, Failure> {
    let prior = if proven {
        let Some(bytes) = ready::Transfer::prior(admission, path, job)? else {
            return Ok(None);
        };
        Some(bytes)
    } else {
        None
    };
    let bundle = match packed {
        Some(bundle) => bundle,
        None => {
            let ticket = &job.prepared.ticket;
            let (ticket, selected, ()) = Ticket::load(admission, path, ticket, |_, _, _| Ok(()))?;
            bridge::prepare(admission, ticket, selected)?
        }
    };
    let route = match program {
        Some(p) => Route::Program(p),
        None => {
            let header = pull::frame(job, bundle.len(), buf)?;
            let transfer = prior
                .map(|prior| ready::Transfer::prepare(admission, path, job, prior, header, &bundle))
                .transpose()?;
            Route::Worker(header, transfer)
        }
    };
    Ok(Some((route, bundle)))
}

fn finish(
    path: &Path,
    expected: Option<&queue::Queue>,
    job: &[u8; 32],
    verdict: &str,
    proof: &[u8; 32],
    retained: Option<u64>,
    again: Option<&str>,
) -> Result<(), Failure> {
    if !matches!(verdict, "pass" | "fail") {
        return Err(Failure::Usage);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        if expected
            .is_some_and(|q| q.ready.store_id != db.ready.store_id || q.ready.store_epoch != epoch)
        {
            return Err(io::Error::other("check queue store changed").into());
        }
        let args = &[
            Arg::Value(Bytes(job)),
            Arg::Value(Bytes(&epoch)),
            Arg::Value(Text(verdict)),
            Arg::Value(Bytes(proof)),
            Arg::Value(Uint(checks::timestamp_ms())),
        ];
        // One transaction, or a failure that is to run again would read as
        // one that is not meanwhile.
        let keep = [
            Arg::Value(Bytes(job)),
            Arg::Value(Bytes(proof)),
            Arg::Value(Uint(retained.unwrap_or_default())),
        ];
        let second = [
            Arg::Value(Bytes(job)),
            Arg::Value(Text(again.unwrap_or_default())),
        ];
        let mut calls = [CallIn {
            statement: db.statement("complete_check")?,
            args,
        }; 3];
        let failed = verdict == "fail" && again.is_none();
        let more: [(bool, &str, &[Arg<'_>]); 3] = [
            (retained.is_some(), "keep_report", &keep),
            (again.is_some(), "run_again", &second),
            (failed, "explained", &[Arg::Value(Bytes(job))]),
        ];
        let mut count = 1;
        for (_, name, args) in more.into_iter().filter(|(due, ..)| *due) {
            if let Some(call) = calls.get_mut(count) {
                let statement = db.statement(name)?;
                *call = CallIn { statement, args };
                count += 1;
            }
        }
        if !db.txn(calls.get(..count).ok_or_else(invalid)?)? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}

fn log(path: &Path, pin: Pin<'_>, key: &[u8; 32], mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                db.query(
                    "job_log",
                    &[
                        Arg::Value(Uint(pin.revision)),
                        Arg::Value(Bytes(key)),
                        Arg::Value(Uint(after)),
                    ],
                    |row| {
                        after = number(&row, 0)?;
                        count += 1;
                        write!(
                            out,
                            "{after} {} {} {} {} ",
                            Id::Sha256(bytes(&row, 1)?),
                            Id::Sha256(bytes(&row, 2)?),
                            text(&row, 3)?,
                            text(&row, 4)?
                        )?;
                        if matches!(row.get(5), Some(Value::Null)) {
                            writeln!(out, "-")?;
                        } else {
                            writeln!(out, "{}", Id::Sha256(bytes(&row, 5)?))?;
                        }
                        Ok(())
                    },
                )?;
                if count < 32 {
                    return Ok(());
                }
            }
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn program(
    admission: &impl Reservations,
    args: impl Iterator<Item = OsString>,
) -> Result<Vec<OsString>, Failure> {
    let mut argv = Vec::new();
    program_args(args, |a| {
        td_alloc::push_in(admission, &mut argv, a).map_err(|_| refs::Error::Allocation.into())
    })?;
    Ok(argv)
}

pub(super) fn interval(mode: &str) -> Result<Option<std::time::Duration>, Failure> {
    match mode {
        "once" => Ok(None),
        n => match revision_number(n)? {
            seconds @ 1..=3600 => Ok(Some(std::time::Duration::from_secs(seconds))),
            _ => Err(Failure::Usage),
        },
    }
}

fn watch(
    admission: &(impl Reservations + Sync),
    path: &Path,
    identity: &str,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (Some(suite), Some(mode)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let suite = checks::digest(arg(&suite)?)?;
    let interval = interval(arg(&mode)?)?;
    let argv = program(admission, args)?;
    let mut seen = Seen::default();
    let mut pass = || {
        schedule::prepare(
            admission,
            path,
            identity,
            schedule::Mode::Automatic(&suite),
            &mut seen.stacks,
            &mut out,
        )?;
        for dispatch in [
            Dispatch::AllFull(&argv),
            Dispatch::AllRecords(&argv),
            Dispatch::AllExact(&argv),
        ] {
            claim(admission, path, &suite, None, dispatch, &mut seen, &mut out)?;
        }
        Ok(())
    };
    let Some(interval) = interval else {
        return pass();
    };
    let mut stalled = stalled::Service::new("check-queue", None);
    loop {
        let result = pass();
        let lack = result.as_ref().err().and_then(Failure::passing);
        stalled.tell(lack);
        match lack {
            Some(why) => writeln!(
                io::stderr().lock(),
                "td-forge: check-queue: {why}, retrying"
            )?,
            None => result?,
        }
        std::thread::sleep(interval);
    }
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    out: impl Write,
) -> Result<(), Failure> {
    if command == "free-checks" {
        return match args.next() {
            None => retry::free(path),
            Some(_) => Err(Failure::Usage),
        };
    }
    let first = args.next().ok_or(Failure::Usage)?;
    if command == "check-report" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let data = ready::read_report(admission, path, &checks::digest(arg(&first)?)?)?;
        let mut out = out;
        out.write_all(&data)?;
        return Ok(out.flush()?);
    }
    if matches!(command, "serve-builder" | "serve-ready") {
        let ready = command == "serve-ready";
        let (Some(identity), Some(suite)) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let retry = match (args.next(), args.next(), args.next(), args.next()) {
            (None, None, None, None) => None,
            (Some(t), Some(j), Some(state), None) if ready => {
                Some(Retry::parse(arg(&t)?, arg(&j)?, arg(&state)?)?)
            }
            _ => return Err(Failure::Usage),
        };
        let identity = arg(&identity)?;
        let suite = checks::digest(arg(&suite)?)?;
        schedule::committer(identity, &mut [0; 1024])?;
        mirror::check_name(arg(&first)?)?;
        if ready
            && matches!(
                connect(policy)?.ok_or(refs::Error::Stale)?.scope,
                Scope::Branch
            )
        {
            return Err(Failure::Usage);
        }
        let request = pull::accept(&suite, if ready { pull::READY } else { pull::LIVE })?;
        if retry.is_some() && !matches!(request, pull::Request::Work { .. }) {
            return Err(Failure::Usage);
        }
        let peer = Peer {
            proven: ready,
            second: matches!(request, pull::Request::Work { second: true, .. }),
            compare: matches!(request, pull::Request::Work { compare: true, .. }),
        };
        match request {
            pull::Request::Work { .. } | pull::Request::Light => {}
            pull::Request::Reconcile(job) => {
                return pull::standing(path, arg(&first)?, &job, out);
            }
            pull::Request::Clean => {
                let mut buf = [0; ready::FINDING_LIMIT];
                let text = pull::said(&mut buf)?;
                return pool::clean(path, arg(&first)?, &suite, text);
            }
            pull::Request::State => {
                let mut buf = [0; machine::LIMIT];
                let text = pull::said(&mut buf)?;
                own::machines::builder(path, arg(&first)?, &suite, text)?;
                return waiting::write(admission, path, out);
            }
            pull::Request::Full { free, needed } => {
                return pool::full(path, arg(&first)?, &suite, free, needed);
            }
        }
        let light = matches!(request, pull::Request::Light);
        let kind = match (light, retry.is_some()) {
            (true, _) => pool::Kind::Light,
            (_, true) => pool::Kind::Retry,
            _ => pool::Kind::Full,
        };
        let slot = pool::Slot::open(path, arg(&first)?, &suite, kind)?;
        let mut seen = Seen::default();
        let mut out = out;
        loop {
            if slot.selected(path)? {
                // Free lost jobs' checks before claiming: they may be retried.
                pool::sweep(path);
                // A small slot leaves it to `prepare-live` and the others.
                if retry.is_none() && !light {
                    schedule::prepare(
                        admission,
                        path,
                        identity,
                        schedule::Mode::Automatic(&suite),
                        &mut seen.stacks,
                        io::sink(),
                    )?;
                }
                claim(
                    admission,
                    path,
                    &suite,
                    retry.as_ref(),
                    Dispatch::Pool(&slot, peer),
                    &mut seen,
                    &mut out,
                )?;
                if slot.busy() {
                    return Ok(());
                }
                slot.waiting(path)?;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            pull::ping(&mut out)?;
        }
    }
    if command == "serve-check" {
        let (Some(suite), None) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let suite = checks::digest(arg(&suite)?)?;
        schedule::committer(arg(&first)?, &mut [0; 1024])?;
        let pull::Request::Work { .. } = pull::accept(&suite, pull::MAGIC)? else {
            return Err(invalid().into());
        };
        schedule::prepare(
            admission,
            path,
            arg(&first)?,
            schedule::Mode::Automatic(&suite),
            &mut None,
            io::sink(),
        )?;
        return claim(
            admission,
            path,
            &suite,
            None,
            Dispatch::Offer,
            &mut Seen::default(),
            out,
        );
    }
    if command == "check-queue" {
        return watch(admission, path, arg(&first)?, args, out);
    }
    if command == "retry-check" {
        let (Some(ticket), Some(job), Some(state), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        let retry = Retry::parse(arg(&ticket)?, arg(&job)?, arg(&state)?)?;
        return retry::run(admission, path, &checks::digest(arg(&first)?)?, &retry, out);
    }
    if matches!(command, "run-check" | "claim-check") {
        let suite = checks::digest(arg(&first)?)?;
        let mut args = args.peekable();
        let retry = if command == "run-check" && args.peek().is_some_and(|a| a != "--") {
            let (Some(ticket), Some(job), Some(state)) = (args.next(), args.next(), args.next())
            else {
                return Err(Failure::Usage);
            };
            Some(Retry::parse(arg(&ticket)?, arg(&job)?, arg(&state)?)?)
        } else {
            None
        };
        let argv;
        let dispatch = if command == "run-check" {
            argv = program(admission, args)?;
            Dispatch::One(&argv)
        } else {
            if args.next().is_some() {
                return Err(Failure::Usage);
            }
            Dispatch::Print
        };
        let seen = &mut Seen::default();
        return claim(admission, path, &suite, retry.as_ref(), dispatch, seen, out);
    }
    match (command, args.next(), args.next(), args.next()) {
        ("complete-check", Some(verdict), Some(proof), None) => finish(
            path,
            None,
            &checks::digest(arg(&first)?)?,
            arg(&verdict)?,
            &checks::digest(arg(&proof)?)?,
            None,
            None,
        ),
        ("job-log", Some(pin), Some(key), None) => log(
            path,
            Pin::parse(&first, &pin)?,
            &checks::digest(arg(&key)?)?,
            out,
        ),
        _ => Err(Failure::Usage),
    }
}
