//! Only the trusted operator can claim or attest check work.
use super::*;
use standing::Place;
mod bridge;
pub(super) use bridge::collect;
pub(crate) mod managed;
mod pull;
pub(crate) mod ready;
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
            Some(group) => Some(group.opening(admission, self.queue.policy.version)?),
            None => None,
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
                slot.assign(
                    admission,
                    db,
                    &root,
                    &self.id,
                    pool::eligible(
                        self.prior != [0; 32],
                        self.prepared.prepared_ms,
                        self.prerequisite
                            .map(|_| self.prepared.checks.full.finished_ms),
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
        match self.prerequisite {
            None => writeln!(out, "0 -")?,
            Some(full) => writeln!(out, "{} {}", full.attempt, Id::Sha256(full.evidence))?,
        }
        out.flush()
    }
}

enum Route<'a> {
    Program(&'a [OsString]),
    Worker(&'a [u8], Option<ready::Transfer>),
}

enum Dispatch<'a> {
    Print,
    Offer,
    Pool(&'a pool::Slot<'a>, bool),
    One(&'a [OsString]),
    AllFull(&'a [OsString]),
    AllRecords(&'a [OsString]),
    AllExact(&'a [OsString]),
}

/// Which check goes first. A result check takes seconds and is all that
/// its landing still waits for, so no full check holds it up. Then goes a
/// group of the line's first branches. A check that only an automatic
/// landing needs yields to every check a PR needs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    Result,
    Group,
    Full,
    Last,
}

impl Turn {
    fn takes(self, item: &queue::Item) -> bool {
        let passed = item
            .prepared
            .as_ref()
            .is_some_and(|p| p.checks.full.state == "pass");
        match self {
            Self::Result => passed,
            Self::Full => !passed,
            Self::Group | Self::Last => true,
        }
    }
}

fn claim(
    admission: &(impl Reservations + Sync),
    path: &Path,
    suite: &[u8; 32],
    retry: Option<&Retry>,
    dispatch: Dispatch<'_>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut queue = queue::select(
        admission,
        path,
        retry.map_or(queue::View::Plain, |r| queue::View::Ticket(&r.ticket)),
    )?;
    if &queue.policy.suite != suite {
        return Err(refs::Error::Stale.into());
    }
    // Within a turn the line goes first, then the older push.
    let line = if queue.items.is_empty() {
        Vec::new()
    } else {
        connect(|db| db.snapshot(|db| standing::line(admission, db)))?
    };
    let mark = |item: &queue::Item| line.iter().find(|m| m.consent.topic == item.name);
    let place = |item: &queue::Item| mark(item).map_or(Place::Out, |m| m.place);
    queue
        .items
        .retain(|item| retry.is_some() || place(item) != Place::Held);
    queue.items.sort_unstable_by_key(|item| {
        let nth = match place(item) {
            Place::Nth(n) => n,
            Place::Held | Place::Out => u64::MAX,
        };
        (nth, item.revision)
    });
    let queue = queue;
    let in_line = |item: &queue::Item| matches!(place(item), Place::Nth(_));
    let lined = queue.items.iter().filter(|item| in_line(item)).count();
    // `claim-check` prints a job whose commits the operator then fetches by
    // ticket, which does not give a group's.
    let grouping = matches!(
        dispatch,
        Dispatch::Pool(..) | Dispatch::Offer | Dispatch::One(_)
    );
    let mut line = Some(line);
    let mut wait = false;
    let (mut formed, mut packed) = (None, None);
    let mut wanted = Vec::new();
    let turns = [Turn::Result, Turn::Group, Turn::Full, Turn::Last].into_iter();
    let turns = turns.flat_map(|turn| {
        (0..)
            .zip(&queue.items)
            .map(move |(i, item)| (turn, i, item))
    });
    for (turn, i, item) in turns.filter(|(turn, _, item)| turn.takes(item)) {
        let last = turn == Turn::Last;
        // Only once no result check is due.
        if let Some(line) = line.take_if(|_| turn != Turn::Result) {
            // Where main's policy lets nothing land by itself, each branch
            // gets the checks of its own, whatever group is still open.
            let allowed = !line.is_empty() && standing::allowed(admission, path)?;
            if allowed && retry.is_none() {
                let next = group::next(admission, path, &queue, &line, grouping)?;
                (formed, packed) = next.group.unzip();
                // If it is not claimed, another caller was first or the
                // line changed: a check of one's own is no substitute.
                wait = next.wait || formed.is_some();
            }
            if allowed {
                wanted = standing::wanted(admission, line)?;
            }
        }
        if wait && i < lined && matches!(turn, Turn::Full | Turn::Last) {
            continue;
        }
        let Some(prepared) = item
            .prepared
            .as_ref()
            .filter(|_| item.disposition == "pending")
        else {
            continue;
        };
        let group = formed
            .as_ref()
            .filter(|g| turn == Turn::Group && g.wanted.ticket == prepared.ticket);
        let checks = &prepared.checks;
        if matches!(
            prepared.state,
            "stale" | "landed" | "approved" | "overridden"
        ) || (prepared.state == "stacked" && group.is_none())
            || retry.is_some_and(|r| r.ticket != prepared.ticket)
        {
            continue;
        }
        // A canceled attempt has no verdict; schedule it again, unless
        // its key lost LOST_RETRIES attempts, which waits for a retry.
        let claimable = |check: &Check| {
            retry.map_or(
                check.state == "unchecked" || (check.state == "canceled" && !check.given_up()),
                |r| check.state == r.state,
            )
        };
        let exact = group.map(|g| &g.wanted).or_else(|| {
            wanted
                .iter()
                .find(|w| last && w.ticket == prepared.ticket && claimable(&w.check))
        });
        let (selected, prerequisite) = if let Some(exact) = exact {
            (&exact.check, None)
        } else if last || turn == Turn::Group {
            continue;
        } else if claimable(&checks.full) {
            (&checks.full, None)
        } else if let Some(record) = checks
            .record
            .as_ref()
            .filter(|r| claimable(r) && checks.full.state == "pass")
        {
            (
                record,
                Some(Pass {
                    attempt: checks.full.attempt,
                    evidence: checks.full.evidence.ok_or_else(invalid)?,
                }),
            )
        } else {
            continue;
        };
        let expected = retry.map_or(selected.state, |r| r.state);
        let program = match dispatch {
            Dispatch::Print | Dispatch::Offer | Dispatch::Pool(..) => None,
            Dispatch::One(argv) => Some(argv),
            Dispatch::AllFull(argv) if prerequisite.is_none() && !last => Some(argv),
            Dispatch::AllRecords(argv) if prerequisite.is_some() => Some(argv),
            Dispatch::AllExact(argv) if last => Some(argv),
            _ => continue,
        };
        let mut id = [0; 32];
        td_primitives::random::fill(&mut id).map_err(|_| io::Error::other("job ID"))?;
        let job = Job {
            attempt: selected.attempt.checked_add(1).ok_or_else(invalid)?,
            prior: retry.map_or([0; 32], |r| r.job),
            expected,
            id,
            queue: &queue,
            item,
            prepared,
            prerequisite,
            exact,
            group,
        };
        let mut buf = [0; pull::HEADER];
        let proof = if matches!(dispatch, Dispatch::Pool(_, true)) {
            let Some(bytes) = ready::Transfer::prior(admission, path, &job)? else {
                continue;
            };
            Some(bytes)
        } else {
            None
        };
        let input = if !matches!(dispatch, Dispatch::Print) {
            let bundle = if group.is_some() {
                packed.take().ok_or_else(invalid)?
            } else {
                match Ticket::load(admission, path, &prepared.ticket, |_, _, _| Ok(())) {
                    Ok((ticket, selected, ())) => bridge::prepare(admission, ticket, selected)?,
                    Err(Failure::Refs(refs::Error::Stale)) => continue,
                    Err(e) => return Err(e),
                }
            };
            let route = match program {
                Some(p) => Route::Program(p),
                None => {
                    let header = pull::frame(&job, bundle.len(), &mut buf)?;
                    let transfer = proof
                        .map(|prior| ready::Transfer::prepare(&job, prior, header, &bundle))
                        .transpose()?;
                    Route::Worker(header, transfer)
                }
            };
            Some((route, bundle))
        } else {
            None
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
    if matches!(dispatch, Dispatch::Offer) {
        pull::idle(out)?;
    }
    Ok(())
}

fn finish(
    path: &Path,
    expected: Option<&queue::Queue>,
    job: &[u8; 32],
    verdict: &str,
    proof: &[u8; 32],
    retained: Option<u64>,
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
        let Some(size) = retained else {
            return apply(db, "complete_check", args);
        };
        if !db.txn(&[
            CallIn {
                statement: db.statement("complete_check")?,
                args,
            },
            CallIn {
                statement: db.statement("keep_report")?,
                args: &[
                    Arg::Value(Bytes(job)),
                    Arg::Value(Bytes(proof)),
                    Arg::Value(Uint(size)),
                ],
            },
        ])? {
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
    let mut seen = None;
    loop {
        schedule::prepare(
            admission,
            path,
            identity,
            schedule::Mode::Automatic(&suite),
            &mut seen,
            &mut out,
        )?;
        for dispatch in [
            Dispatch::AllFull(&argv),
            Dispatch::AllRecords(&argv),
            Dispatch::AllExact(&argv),
        ] {
            claim(admission, path, &suite, None, dispatch, &mut out)?;
        }
        let Some(interval) = interval else {
            return Ok(());
        };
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
        if retry.is_some() && !matches!(request, pull::Request::Work) {
            return Err(Failure::Usage);
        }
        match request {
            pull::Request::Work => {}
            pull::Request::Reconcile(job) => {
                return pull::standing(path, arg(&first)?, &job, out);
            }
            pull::Request::Full { free, needed } => {
                return pool::full(path, arg(&first)?, &suite, free, needed);
            }
        }
        let slot = pool::Slot::open(path, arg(&first)?, &suite, retry.is_some())?;
        let mut out = out;
        let mut seen = None;
        loop {
            if slot.selected(path)? {
                // Free lost jobs' checks before claiming: they may be retried.
                pool::sweep(path);
                if retry.is_none() {
                    schedule::prepare(
                        admission,
                        path,
                        identity,
                        schedule::Mode::Automatic(&suite),
                        &mut seen,
                        io::sink(),
                    )?;
                }
                claim(
                    admission,
                    path,
                    &suite,
                    retry.as_ref(),
                    Dispatch::Pool(&slot, ready),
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
        let pull::Request::Work = pull::accept(&suite, pull::MAGIC)? else {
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
        return claim(admission, path, &suite, None, Dispatch::Offer, out);
    }
    if command == "check-queue" {
        return watch(admission, path, arg(&first)?, args, out);
    }
    if matches!(command, "run-check" | "claim-check" | "retry-check") {
        let suite = checks::digest(arg(&first)?)?;
        let mut args = args.peekable();
        let retry = if command == "retry-check"
            || (command == "run-check" && args.peek().is_some_and(|a| a != "--"))
        {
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
        return claim(admission, path, &suite, retry.as_ref(), dispatch, out);
    }
    match (command, args.next(), args.next(), args.next()) {
        ("complete-check", Some(verdict), Some(proof), None) => finish(
            path,
            None,
            &checks::digest(arg(&first)?)?,
            arg(&verdict)?,
            &checks::digest(arg(&proof)?)?,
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
