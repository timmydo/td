//! Local protected main and operator integration policy.
use super::*;
mod awaited;
mod builders;
mod by_name;
pub(crate) use by_name::Stop;
mod documents;
mod jobs;
pub(crate) use jobs::{managed, ready, worker};
mod group;
mod land;
mod large;
mod light;
pub(crate) mod machine;
mod mirror;
pub(super) use mirror::check_name;
mod notes;
pub(super) mod opinion;
mod order;
mod overrides;
pub(super) mod own;
mod pool;
mod queue;
mod repack;
mod reports;
mod restart;
mod review;
pub(crate) mod reviewer;
mod schedule;
mod second;
mod set_main;
mod size;
mod stack;
mod stalled;
mod standing;
mod waiting;

#[derive(Clone, Copy)]
enum Scope {
    Branch,
    Candidate,
    Split,
}

impl Scope {
    fn parse(s: &str) -> Result<Self, Failure> {
        match s {
            "branch" => Ok(Self::Branch),
            "candidate" => Ok(Self::Candidate),
            "split" => Ok(Self::Split),
            _ => Err(Failure::Usage),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Candidate => "candidate",
            Self::Split => "split",
        }
    }

    // The store spells the branch scope `topic`.
    fn stored(s: &str) -> Result<Self, Failure> {
        Self::parse(if s == "topic" { "branch" } else { s })
    }

    fn column(self) -> &'static str {
        match self {
            Self::Branch => "topic",
            other => other.name(),
        }
    }
}

struct Policy {
    version: u64,
    scope: Scope,
    suite: [u8; 32],
}

pub(super) fn protected(db: &mut Db<'_>) -> Result<bool, Failure> {
    Ok(policy(db)?.is_some())
}

fn policy(db: &mut Db<'_>) -> Result<Option<Policy>, Failure> {
    let mut result = None;
    db.query("policy", &[], |r| {
        result = Some(Policy {
            version: number(&r, 0)?,
            scope: Scope::stored(text(&r, 1)?).map_err(|_| invalid())?,
            suite: bytes(&r, 2)?,
        });
        Ok(())
    })?;
    Ok(result)
}

fn apply(db: &mut Db<'_>, name: &str, args: &[Arg<'_>]) -> Result<(), Failure> {
    if !db.txn(&[CallIn {
        statement: db.statement(name)?,
        args,
    }])? {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

fn program_args(
    mut args: impl Iterator<Item = OsString>,
    visit: impl FnMut(OsString) -> Result<(), Failure>,
) -> Result<(), Failure> {
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        return Err(Failure::Usage);
    }
    program_words(args, visit)
}

fn program_words(
    args: impl Iterator<Item = OsString>,
    mut visit: impl FnMut(OsString) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut count = 0;
    for arg in args {
        if count >= 32 || arg.len() > 1024 || (count == 0 && !Path::new(&arg).is_absolute()) {
            return Err(Failure::Usage);
        }
        visit(arg)?;
        count += 1;
    }
    if count == 0 {
        return Err(Failure::Usage);
    }
    Ok(())
}

fn arg(s: &std::ffi::OsStr) -> Result<&str, Failure> {
    s.to_str().ok_or(Failure::Usage)
}

pub(crate) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if matches!(
        command,
        "add-mirror"
            | "mirrors"
            | "mirror-status"
            | "mirror-log"
            | "resume-mirror"
            | "publish"
            | "publish-through"
            | "publish-queue"
            | "publish-live"
    ) {
        return mirror::run(admission, command, path, args, out);
    }
    if command == "builder-status" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return pool::status(admission, path, out);
    }
    if command == "machines" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return own::machines::print(admission, path, out);
    }
    if matches!(
        command,
        "job-builder" | "builders" | "builder-log" | "set-builder"
    ) {
        return builders::run(command, path, args, out);
    }
    if command == "review-scgi" {
        let (Some(host), Some(actor), Some(run)) = (args.next(), args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let (keys, appliance) = match (args.next(), args.next(), args.next(), args.next()) {
            (None, None, None, None) => (None, false),
            (Some(flag), Some(dir), None, None) if flag == "--passkeys" => (Some(dir), false),
            (Some(flag), Some(dir), Some(mode), None)
                if flag == "--passkeys" && mode == "--appliance-keys" =>
            {
                (Some(dir), true)
            }
            _ => return Err(Failure::Usage),
        };
        return review::listen(
            path,
            arg(&host)?,
            arg(&actor)?,
            Path::new(&run),
            keys.as_deref().map(Path::new),
            appliance,
        );
    }
    if matches!(
        command,
        "pair-review" | "revoke-review" | "register-passkey" | "revoke-passkeys"
    ) {
        let code = args.next();
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return review::control(path, command, code.as_deref().map(arg).transpose()?, out);
    }
    if opinion::COMMANDS.contains(&command) {
        return opinion::run(admission, command, path, args, out);
    }
    if command == "review-cgi" {
        let (Some(host), Some(actor), None) = (args.next(), args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        return review::run(admission, path, arg(&host)?, arg(&actor)?, out);
    }
    if matches!(command, "comment" | "request-changes" | "feedback") {
        // A line of a tracked task's candidate begins with its ticket.
        let mut args = args.peekable();
        let branch = |s: &OsString| arg(s).is_ok_and(|s| checks::digest(s).is_err());
        if command == "comment" && args.peek().is_some_and(branch) {
            return opinion::run(admission, command, path, args, out);
        }
        return review::feedback::run(admission, command, path, args, out);
    }
    if command == "land-now" {
        return by_name::land_now(admission, path, args, out);
    }
    if opinion::accept::COMMANDS.contains(&command) {
        return by_name::accept(admission, path, command, args, out);
    }
    // Their first word is a ticket, or else a branch.
    let mut args = args.peekable();
    if by_name::COMMANDS.contains(&command)
        && args
            .peek()
            .is_some_and(|s| arg(s).is_ok_and(|s| checks::digest(s).is_err()))
    {
        if command == "land-when-ready" {
            return by_name::stand(admission, path, args, out);
        }
        let name = args.next().ok_or(Failure::Usage)?;
        let mut buf = [0; overrides::REASON];
        let reason = match command {
            "override-checks" => overrides::joined(args, &mut buf)?,
            _ if args.next().is_some() => return Err(Failure::Usage),
            _ => "",
        };
        return by_name::decide(admission, path, command, arg(&name)?, reason, out);
    }
    if standing::COMMANDS.contains(&command) {
        return standing::run(admission, command, path, args, out);
    }
    if command == "override-checks" {
        return overrides::run(path, args);
    }
    if command == "set-main" {
        return set_main::run(admission, path, args, out);
    }
    if command == "main-size" {
        return size::run(admission, path, args, out);
    }
    if command == "repack-main" {
        return repack::run(admission, path, args, out);
    }
    if command == "review-audit" {
        let (Some(ticket), None) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let ticket = checks::digest(arg(&ticket)?)?;
        // An ID from the landing log names a landing or a move of main.
        return match review::audit(path, &ticket, &mut out) {
            Err(Failure::MissingCandidate) if set_main::audit(path, &ticket, &mut out)? => Ok(()),
            result => result,
        };
    }
    if command == "prepare-live" {
        let (Some(who), Some(suite), Some(seconds), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        let identity = arg(&who)?;
        let suite = checks::digest(arg(&suite)?)?;
        let mut sweep = None;
        let mut retries = standing::Retries::default();
        let mut judged = standing::Judged::default();
        let mut seen = None;
        return schedule::repeat(command, None, arg(&seconds)?, || {
            if sweep.is_none() {
                issues::begin_landed()?;
            }
            loop {
                schedule::prepare(
                    admission,
                    path,
                    identity,
                    schedule::Mode::Automatic(&suite),
                    &mut seen,
                    &mut out,
                )?;
                // A landing moves main under every other candidate.
                if !standing::pass(admission, path, &mut retries, &mut judged, &mut out)? {
                    break;
                }
            }
            if sweep.is_none_or(|time: std::time::Instant| time.elapsed().as_secs() >= 60) {
                ready::expire_logs(path);
                pool::sweep(path);
                sweep = Some(std::time::Instant::now());
            }
            issues::close_landed(&mut out)?;
            review::file_findings(admission, path, &mut out);
            restart::tell(admission, path);
            Ok(())
        });
    }
    if command == "prepare-queue" {
        let (Some(who), None) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let (who, mode) = (arg(&who)?, schedule::Mode::Manual);
        return schedule::prepare(admission, path, who, mode, &mut None, out);
    }
    if matches!(
        command,
        "serve-ready"
            | "check-report"
            | "serve-builder"
            | "retry-check"
            | "free-checks"
            | "job-log"
    ) {
        return jobs::run(admission, command, path, args, out);
    }
    if command == "queue" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return queue::list(admission, path, out);
    }
    if command == "landing-log" {
        let after = match (args.next(), args.next()) {
            (None, None) => 0,
            (Some(n), None) => previous_number(arg(&n)?)?,
            _ => return Err(Failure::Usage),
        };
        return land::history(admission, path, after, out);
    }
    if matches!(command, "land" | "landed-bundle") {
        let (Some(token), Some(id), None) = (args.next(), args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let token = checks::digest(arg(&token)?)?;
        let id = arg(&id)?;
        if Id::from_hex(Format::Sha1, id).is_none() && Id::from_hex(Format::Sha256, id).is_none() {
            return Err(Failure::Usage);
        }
        if command == "landed-bundle" {
            return land::bundle(admission, path, &token, id, out);
        }
        return land::run(admission, path, &token, id, land::Intent::Approved(None));
    }
    if matches!(
        command,
        "candidate-bundle" | "candidate-diff" | "candidate-series" | "candidate-diff-series"
    ) {
        let (Some(raw), None) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let ticket = checks::digest(arg(&raw)?)?;
        let (ticket, selected, main) = Ticket::view(admission, path, &ticket, |db, _, lease| {
            if lease.current || command != "candidate-bundle" {
                return Ok(None);
            }
            stack::main_under(db, lease)
        })?;
        // Nobody has the result below that a stacked one goes on.
        if let Some(main) = main {
            let objects = connect(|db| Ok(Objects::open(path, &db.ready.store_id, false)?))?;
            return stack::bundle(admission, &objects, main, (ticket, selected), out);
        }
        return ticket.inspect(admission, selected, command, out);
    }
    if matches!(command, "approve" | "candidate-status") {
        let ticket = args.next().ok_or(Failure::Usage)?;
        let ticket = checks::digest(arg(&ticket)?)?;
        if command == "candidate-status" && args.next().is_none() {
            return status(path, &ticket, out);
        }
        let ("approve", Some(id), Some(n), Some(e)) =
            (command, args.next(), args.next(), args.next())
        else {
            return Err(Failure::Usage);
        };
        let result = arg(&id)?;
        if Id::from_hex(Format::Sha1, result).is_none()
            && Id::from_hex(Format::Sha256, result).is_none()
        {
            return Err(Failure::Usage);
        }
        let (record_attempt, record_evidence) = match (args.next(), args.next(), args.next()) {
            (None, None, None) => (0, [0; 32]),
            (Some(n), Some(e), None) => (revision_number(arg(&n)?)?, checks::digest(arg(&e)?)?),
            _ => return Err(Failure::Usage),
        };
        // `0 -`, as candidate-status prints no attempt, approves under an override.
        let pass = if (arg(&n)?, arg(&e)?, record_attempt) == ("0", "-", 0) {
            Pass::NONE
        } else {
            Pass {
                attempt: revision_number(arg(&n)?)?,
                evidence: checks::digest(arg(&e)?)?,
            }
        };
        return approve(
            admission,
            path,
            &ticket,
            result,
            pass,
            Pass {
                attempt: record_attempt,
                evidence: record_evidence,
            },
        );
    }
    if matches!(command, "prepare" | "candidate-log") {
        let (Some(topic), Some(pin)) = (args.next(), args.next()) else {
            return Err(Failure::Usage);
        };
        let pin = Pin::parse(&topic, &pin)?;
        if command == "candidate-log" {
            if args.next().is_some() {
                return Err(Failure::Usage);
            }
            return history(path, pin, out);
        }
        let (Some(against), Some(through), Some(who), Some(prev), None) = (
            args.next(),
            args.next(),
            args.next(),
            args.next(),
            args.next(),
        ) else {
            return Err(Failure::Usage);
        };
        let mut request = Request {
            pin,
            against: arg(&against)?,
            below: None,
            through: arg(&through)?,
            who: who.as_encoded_bytes(),
            previous: previous_number(arg(&prev)?)?,
            floor: None,
        };
        request.parse()?;
        // What each push sits on may have changed since the last pass.
        stack::refresh(admission, path, &mut None)?;
        let queue = queue::select(admission, path, queue::View::Plain)?;
        let mut items = queue.items.iter();
        let item = items.find(|i| i.name == request.pin.name);
        let mut hex = [0; 64];
        if let Some((item, base)) = item.and_then(|i| Some((i, i.base.against()?))) {
            // On main instead it holds what an open PR below does too.
            if schedule::hex(&mut hex, base)? == request.against {
                request.below = item.base.below();
                request.floor = item.stack.as_ref().and_then(|s| s.floor);
            }
        }
        return request.prepare(admission, path, None, out);
    }
    if command == "main-policy" && args.next().is_none() {
        return connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            let settings = db.snapshot(|db| {
                current(db)?;
                policy(db)
            })?;
            if let Some(p) = settings {
                writeln!(
                    out,
                    "{} {} {}",
                    p.version,
                    p.scope.name(),
                    Id::Sha256(p.suite)
                )?;
            } else {
                writeln!(out, "unprotected")?;
            }
            Ok(out.flush()?)
        });
    }
    let ("protect-main", Some(tip), Some(previous), Some(scope), Some(suite), None) = (
        command,
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ) else {
        return Err(Failure::Usage);
    };
    let tip = arg(&tip)?;
    let previous = previous_number(arg(&previous)?)?;
    if previous == u64::MAX
        || (Id::from_hex(Format::Sha1, tip).is_none()
            && Id::from_hex(Format::Sha256, tip).is_none())
    {
        return Err(Failure::Usage);
    }
    let scope = Scope::parse(arg(&scope)?)?;
    let suite = checks::digest(arg(&suite)?)?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        apply(
            db,
            "protect",
            &[
                Arg::Value(Text(tip)),
                Arg::Value(Uint(previous)),
                Arg::Value(Text(scope.column())),
                Arg::Value(Bytes(&suite)),
            ],
        )
    })
}

pub(super) const MAIN: &str = "refs/heads/main";

/// A branch under `draft/` is never prepared, so nothing checks or lands it.
pub(super) fn is_draft(name: &str) -> bool {
    name.starts_with("refs/heads/draft/")
}

fn history(path: &Path, pin: Pin<'_>, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            pin.require_event(db)?;
            let mut after = 0;
            loop {
                let mut count = 0;
                db.query(
                    "plans",
                    &[Arg::Value(Uint(pin.revision)), Arg::Value(Uint(after))],
                    |r| {
                        after = number(&r, 0)?;
                        writeln!(
                            out,
                            "{after} {} {} {} {} {} {} {} {} {} {} {}",
                            Id::Sha256(bytes(&r, 1)?),
                            text(&r, 11)?,
                            text(&r, 2)?,
                            text(&r, 3)?,
                            text(&r, 4)?,
                            text(&r, 5)?,
                            number(&r, 6)?,
                            number(&r, 7)?,
                            Scope::stored(text(&r, 8)?).map_err(|_| invalid())?.name(),
                            Id::Sha256(bytes(&r, 9)?),
                            Id::Sha256(bytes(&r, 10)?)
                        )?;
                        count += 1;
                        Ok(())
                    },
                )?;
                if count < 32 {
                    return Ok(());
                }
            }
        })?;
        Ok(out.flush()?)
    })
}

fn same_store(ready: &td_db_client::wire::Ready, pair: &Pair<'_>) -> Result<(), Failure> {
    if ready.store_id != pair.ready.store_id || ready.store_epoch != pair.ready.store_epoch {
        return Err(io::Error::other("preparation store changed").into());
    }
    Ok(())
}

struct Request<'a> {
    pin: Pin<'a>,
    /// Main's tip, or the result of `below`.
    against: &'a str,
    /// The candidate it goes on, as the queue says.
    below: Option<[u8; 32]>,
    through: &'a str,
    who: &'a [u8],
    previous: u64,
    /// Where its own commits begin, if the caller knows.
    floor: Option<Id>,
}

/// What a PR is prepared on: main, or the result of another candidate.
struct Ground {
    main: Head,
    below: Option<([u8; 32], Ticket, Selected)>,
    floor: Option<Id>,
}

/// What a replay refuses of a push.
struct Refused {
    commit: Id,
    /// The file in conflict; without one it is the commit's headers.
    path: Option<Vec<u8>>,
    /// The files, NUL after each, that main changed as well since the push
    /// left it, as far as that is known.
    both: Vec<u8>,
}

impl Request<'_> {
    /// Load what `against` names: main, or all of the PR below.
    fn ground(
        &self,
        admission: &impl Reservations,
        db: &mut Db<'_>,
        path: &Path,
        format: Format,
        submission: &Head,
    ) -> Result<Ground, Failure> {
        let against = Id::from_hex(format, self.against).ok_or(Failure::StaleTip)?;
        let main = branch(admission, db, format, MAIN)?.ok_or(Failure::MissingBranch)?;
        let Some(ticket) = self.below else {
            if main.id != against {
                return Err(Failure::StaleTip);
            }
            return Ok(Ground {
                main,
                below: None,
                floor: self.floor.or(submission.integrated),
            });
        };
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let lease = stack::lease(db, &ticket)?;
        let (lower, selected) = Ticket::find(admission, db, objects, &ticket, &lease)?;
        if lower.result != against || lower.through != selected.submission.id {
            return Err(Failure::StaleTip);
        }
        Ok(Ground {
            main,
            below: Some((ticket, lower, selected)),
            floor: self.floor,
        })
    }

    /// Replay the commits again and store nothing, to say what is in their
    /// way. None if nothing is any more, or if it is no commit's.
    fn refused(
        &self,
        admission: &impl Reservations,
        path: &Path,
    ) -> Result<Option<Refused>, Failure> {
        use td_git::pack::{Error, ReplayError};
        let (_, last, who) = self.parse()?;
        let (objects, format, submission, ground) = connect(|db| {
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                self.pin.require_active(db)?;
                let submission =
                    branch(admission, db, format, self.pin.name)?.ok_or(Failure::MissingBranch)?;
                let ground = self.ground(admission, db, path, format, &submission)?;
                Ok((objects, format, submission, ground))
            })
        })?;
        let tip = checked_tip(format, self.pin.name, self.pin.tip, &submission)?;
        let refused = objects.inspect(admission, &submission, tip, |topic| {
            if let Some(id) = ground.floor {
                topic.replay_after(id)?;
            }
            let replay = |target: &mut Reader<'_, _>| {
                let mut commits = Vec::new();
                Ok(
                    match topic.landing_series(target, last, who, &mut commits) {
                        Err(ReplayError::Conflict { commit, path }) => Some((commit, Some(path))),
                        Err(ReplayError::ExtraHeaders(commit)) => Some((commit, None)),
                        Err(ReplayError::Invalid(e)) => return Err(e.into()),
                        _ => None,
                    },
                )
            };
            match &ground.below {
                None => {
                    let onto = checked_tip(format, MAIN, self.against, &ground.main)?;
                    objects.inspect(admission, &ground.main, onto, replay)
                }
                Some((_, lower, selected)) => {
                    stack::inspect_result(admission, lower, selected, replay)
                }
            }
        })?;
        let Some((commit, path)) = refused else {
            return Ok(None);
        };
        let mut both = Vec::new();
        // The comparison begins where the push left main.
        if path.is_some() && ground.below.is_none() && ground.floor.is_none() {
            let onto = checked_tip(format, MAIN, self.against, &ground.main)?;
            objects.inspect(admission, &submission, tip, |topic| {
                objects.inspect(admission, &ground.main, onto, |target| {
                    match topic.review_overlap(target, &mut both) {
                        Err(Error::Limit | Error::Exceeds(_)) => Ok(()),
                        other => Ok(other?),
                    }
                })
            })?;
        }
        Ok(Some(Refused { commit, path, both }))
    }

    /// The candidate's sequence, last commit and committer.
    fn parse(&self) -> Result<(u64, Id, td_git::object::Committer<'_>), Failure> {
        if is_draft(self.pin.name) {
            return Err(Failure::Draft);
        }
        let sequence = self.previous.checked_add(1).ok_or(Failure::Usage)?;
        let last = self.pin.parse_id(self.through)?;
        self.pin.parse_id(self.against)?;
        let who = td_git::object::Committer::parse(self.who).ok_or(Failure::Usage)?;
        Ok((sequence, last, who))
    }

    fn prepare(
        &self,
        admission: &(impl Reservations + Sync),
        path: &Path,
        expected: Option<(&queue::Queue, u64)>,
        mut out: impl Write,
    ) -> Result<(), Failure> {
        use td_git::object::Commit;
        let (sequence, last, who) = self.parse()?;
        let lease = [
            Arg::Value(Text(self.pin.name)),
            Arg::Value(Uint(self.pin.revision)),
            Arg::Value(Text(self.pin.tip)),
        ];
        let (objects, ready, format, submission, ground, policy, decision) = connect(|db| {
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                self.pin.require_active(db)?;
                let submission =
                    branch(admission, db, format, self.pin.name)?.ok_or(Failure::MissingBranch)?;
                let p = policy(db)?.ok_or(refs::Error::Stale)?;
                let mut decision = None;
                db.query("preparation", &lease, |r| {
                    if number(&r, 1)? == self.previous {
                        decision = Some(number(&r, 0)?);
                    }
                    Ok(())
                })?;
                let decision = decision.ok_or(refs::Error::Stale)?;
                let ground = self.ground(admission, db, path, format, &submission)?;
                Ok((objects, db.ready, format, submission, ground, p, decision))
            })
        })?;
        let Ground { main, below, floor } = ground;
        let (target, onto, below) = match below {
            None => (main, stack::named(MAIN)?, None),
            Some((ticket, lower, selected)) => {
                let (head, name, pack) = stack::result(admission, &lower, selected)?;
                (head, name, Some((ticket, pack)))
            }
        };
        let pair = Pair {
            ready,
            objects,
            tip: checked_tip(format, self.pin.name, self.pin.tip, &submission)?,
            onto: checked_tip(format, onto.as_str(), self.against, &target)?,
            floor,
            submission,
            target,
        };
        if let Some((queue, n)) = expected {
            same_store(&queue.ready, &pair)?;
            if n != decision || queue.policy.version != policy.version {
                return Err(refs::Error::Stale.into());
            }
        }
        let (base, id, tree, named) = pair.inspect(admission, |topic, target| {
            let mut commits = Vec::new();
            let base = topic.landing_series(target, last, who, &mut commits)?;
            let rev = commits.last().ok_or_else(invalid)?;
            let commit = Commit::parse(pair.tip.format(), &rev.body).ok_or_else(invalid)?;
            let mut named = issues::Named::new();
            for rev in &commits {
                named.commit(rev.id, &rev.body);
            }
            Ok((base, rev.id, commit.tree, named))
        })?;
        let mut hash = Sha256::new();
        hash.update(b"td-forge suite v1\0");
        hash.update(&pair.ready.store_id);
        hash.update(&pair.ready.store_epoch);
        hash.update(&policy.version.to_be_bytes());
        hash.update(&policy.suite);
        hash.update(&self.pin.revision.to_be_bytes());
        hash.update(base.as_bytes());
        hash.update(last.as_bytes());
        if matches!(policy.scope, Scope::Candidate) {
            hash.update(pair.target.id.as_bytes());
            hash.update(id.as_bytes());
        }
        let context = hash.finalize();
        let mut token = [0u8; 32];
        td_primitives::random::fill(&mut token).map_err(|_| io::Error::other("candidate ID"))?;
        let mut a = [0; 64];
        let mut b = [0; 64];
        let result = format_into(&mut a, format_args!("{id}")).map_err(|_| invalid())?;
        let tree = format_into(&mut b, format_args!("{tree}")).map_err(|_| invalid())?;
        let mut c = [0; 64];
        let source = format_into(&mut c, format_args!("{base}")).map_err(|_| invalid())?;
        let [topic, revision, tip] = lease;
        connect(|db| {
            same_store(&db.ready, &pair)?;
            let args = [
                topic,
                revision,
                tip,
                Arg::Value(Uint(self.previous)),
                Arg::Value(Bytes(&token)),
                Arg::Value(Bytes(&pair.ready.store_epoch)),
                Arg::Value(Text(self.through)),
                Arg::Value(Text(self.against)),
                Arg::Value(Text(result)),
                Arg::Value(Text(tree)),
                Arg::Value(Bytes(self.who)),
                Arg::Value(Uint(decision)),
                Arg::Value(Uint(policy.version)),
                Arg::Value(Bytes(&context)),
                Arg::Value(Text(source)),
                Arg::Value(Uint(checks::timestamp_ms())),
                Arg::Value(
                    below
                        .as_ref()
                        .map_or(Value::Null, |(ticket, _)| Bytes(ticket)),
                ),
                Arg::Value(below.as_ref().map_or(Value::Null, |(_, pack)| Bytes(pack))),
            ];
            let prepare = CallIn {
                statement: db.statement("prepare")?,
                args: &args,
            };
            if !named.txn(db, &token, prepare)? {
                return Err(refs::Error::Stale.into());
            }
            Ok(())
        })?;
        // The next pass records them if this does not.
        if let Err(e) = opinion::family::record(admission, path) {
            stack::report(self.pin.name, &e);
        }
        writeln!(
            out,
            "{sequence} {} {source} {} {} {result} {tree} {decision} {} {} {} {}",
            Id::Sha256(token),
            self.through,
            self.against,
            policy.version,
            policy.scope.name(),
            Id::Sha256(policy.suite),
            Id::Sha256(context)
        )
        .and_then(|()| out.flush())
        .map_err(Failure::Prepared)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pass {
    attempt: u64,
    evidence: [u8; 32],
}

impl Pass {
    /// No check result: an approval under the ticket's override.
    const NONE: Self = Self {
        attempt: 0,
        evidence: [0; 32],
    };

    /// The latest result of a check, if there is one.
    fn of(check: Option<&Check>) -> Self {
        Self {
            attempt: check.map_or(0, |c| c.attempt),
            evidence: check.and_then(|c| c.evidence).unwrap_or([0; 32]),
        }
    }

    fn guard<'a>(
        &'a self,
        ticket: &'a [u8; 32],
        epoch: &'a [u8; 16],
        result: &'a str,
    ) -> [Arg<'a>; 5] {
        [
            Arg::Value(Bytes(ticket)),
            Arg::Value(Bytes(epoch)),
            Arg::Value(Text(result)),
            Arg::Value(Uint(self.attempt)),
            Arg::Value(Bytes(&self.evidence)),
        ]
    }
}

fn approval_args<'a>(guard: [Arg<'a>; 5], record: &'a Pass) -> [Arg<'a>; 7] {
    let [ticket, epoch, result, attempt, evidence] = guard;
    [
        ticket,
        epoch,
        result,
        attempt,
        evidence,
        Arg::Value(Uint(record.attempt)),
        Arg::Value(Bytes(&record.evidence)),
    ]
}

fn approve(
    admission: &impl Reservations,
    path: &Path,
    ticket: &[u8; 32],
    result: &str,
    full: Pass,
    record: Pass,
) -> Result<(), Failure> {
    if full != Pass::NONE {
        land::admit_pass(admission, path, ticket)?;
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let epoch = db.ready.store_epoch;
        let args = approval_args(full.guard(ticket, &epoch, result), &record);
        apply(db, "approve", &args)
    })
}

struct Approval {
    full: Pass,
    record: Option<Pass>,
}
fn approved(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<Option<Approval>, Failure> {
    let mut result = None;
    db.query("approval", &[Arg::Value(Bytes(ticket))], |r| {
        let record = match number(&r, 2)? {
            0 => None,
            attempt => Some(Pass {
                attempt,
                evidence: bytes(&r, 3)?,
            }),
        };
        result = Some(Approval {
            full: Pass {
                attempt: number(&r, 0)?,
                evidence: bytes(&r, 1)?,
            },
            record,
        });
        Ok(())
    })?;
    Ok(result)
}

struct Check {
    state: &'static str,
    attempt: u64,
    finished_ms: u64,
    evidence: Option<[u8; 32]>,
    // The scheduled job of the latest attempt; a manual one has none.
    job: Option<[u8; 32]>,
    // Lost attempts of the key, counted to LOST_RETRIES, only while the
    // latest is canceled.
    lost: u64,
    // `retry-check` put it back, and no builder has taken it since.
    asked: bool,
    /// It failed once, and the forge runs or ran it a second time.
    second: bool,
}

impl Check {
    fn read(db: &mut Db<'_>, revision: u64, context: &[u8; 32]) -> Result<Self, Failure> {
        let mut check = Self {
            state: "unchecked",
            attempt: 0,
            finished_ms: 0,
            evidence: None,
            job: None,
            lost: 0,
            asked: false,
            second: false,
        };
        db.query(
            "latest",
            &[Arg::Value(Uint(revision)), Arg::Value(Bytes(context))],
            |r| {
                check.attempt = number(&r, 0)?;
                check.state = match text(&r, 1)? {
                    "pass" => "pass",
                    "fail" => "fail",
                    "running" => "running",
                    "canceled" => "canceled",
                    _ => return Err(invalid().into()),
                };
                check.asked = stack::flag(&r, 4)?;
                if matches!(check.state, "pass" | "fail") {
                    check.evidence = Some(bytes(&r, 2)?);
                    check.finished_ms = number(&r, 3)?;
                }
                check.second = stack::flag(&r, 6)?;
                // Neither a failure yet nor anything a decision may name.
                if stack::flag(&r, 5)? {
                    check.state = "again";
                    check.evidence = None;
                }
                Ok(())
            },
        )?;
        if check.attempt > 0 {
            db.query(
                "job_origin",
                &[
                    Arg::Value(Uint(revision)),
                    Arg::Value(Bytes(context)),
                    Arg::Value(Uint(check.attempt)),
                ],
                |r| {
                    check.job = Some(bytes(&r, 0)?);
                    Ok(())
                },
            )?;
        }
        if check.state == "canceled" {
            db.query(
                "lost_count",
                &[Arg::Value(Uint(revision)), Arg::Value(Bytes(context))],
                |_| {
                    check.lost += 1;
                    Ok(())
                },
            )?;
        }
        Ok(check)
    }

    /// The state the store has.
    fn stored(&self) -> &'static str {
        match self.state {
            "again" => "fail",
            state => state,
        }
    }

    /// Whether the forge hands it out by itself.
    fn due(&self) -> bool {
        matches!(self.state, "unchecked" | "canceled" | "again")
    }

    /// Its builder was lost too often: only a retry runs it again.
    fn given_up(&self) -> bool {
        self.state == "canceled" && self.lost >= jobs::LOST_RETRIES
    }

    /// Only a retry or a new push can still pass.
    fn failed(&self) -> bool {
        self.state == "fail" || self.given_up()
    }

    fn matches(&self, p: Pass) -> bool {
        self.state == "pass" && self.attempt == p.attempt && self.evidence == Some(p.evidence)
    }

    fn write(&self, out: &mut impl Write, approved: Option<Pass>) -> io::Result<()> {
        write!(out, " {} ", self.attempt)?;
        if let Some(d) = self.evidence {
            write!(out, "{}", Id::Sha256(d))?;
        } else {
            out.write_all(b"-")?;
        }
        match approved {
            Some(p) if p.attempt > 0 => write!(out, " {} {}", p.attempt, Id::Sha256(p.evidence)),
            _ => out.write_all(b" 0 -"),
        }
    }
}

struct Checks {
    full: Check,
    record: Option<Check>,
    approval: Option<Approval>,
    overridden: bool,
}

impl Checks {
    fn read(
        db: &mut Db<'_>,
        revision: u64,
        context: &[u8; 32],
        ticket: &[u8; 32],
        split: bool,
    ) -> Result<Self, Failure> {
        Ok(Self {
            full: Check::read(db, revision, context)?,
            record: split
                .then(|| Check::read(db, revision, ticket))
                .transpose()?,
            approval: approved(db, ticket)?,
            overridden: overrides::exists(db, ticket)?,
        })
    }

    /// Whether the check due next was given up.
    fn given_up(&self) -> bool {
        let record = self.record.as_ref().filter(|_| self.full.state == "pass");
        record.unwrap_or(&self.full).given_up()
    }

    /// Whether these results, or the override for attempt 0, can approve.
    fn admits(&self, full: Pass, record: Option<Pass>) -> bool {
        if full == Pass::NONE {
            return self.overridden && record.is_none_or(|r| r == Pass::NONE);
        }
        let valid = match (&self.record, record) {
            (None, None) => true,
            (Some(check), Some(pass)) => check.matches(pass),
            _ => false,
        };
        valid && self.full.matches(full)
    }

    fn accepted(&self) -> Option<Pass> {
        let approval = self.approval.as_ref()?;
        self.admits(approval.full, approval.record)
            .then_some(approval.full)
    }
}

fn read_status(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<(Checks, &'static str), Failure> {
    let lease = stack::lease(db, ticket)?;
    let checks = lease.checks(db, ticket)?;
    let state = lease_state(db, ticket, &lease, &checks)?;
    Ok((checks, state))
}

/// A candidate's state. One that goes on another PR's result is `stacked`:
/// it can be read and not decided until main is that result.
fn lease_state(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    lease: &stack::Lease,
    checks: &Checks,
) -> Result<&'static str, Failure> {
    let state = classify(db, ticket, lease.current, checks)?;
    if state == "stale" && stack::stands(db, lease)? {
        return Ok("stacked");
    }
    Ok(state)
}

fn classify(
    db: &mut Db<'_>,
    ticket: &[u8; 32],
    current: bool,
    checks: &Checks,
) -> Result<&'static str, Failure> {
    let mut landed = false;
    db.query("landed", &[Arg::Value(Bytes(ticket))], |_| {
        landed = true;
        Ok(())
    })?;
    let state = if landed {
        "landed"
    } else if !current {
        "stale"
    } else if checks.accepted().is_some() {
        "approved"
    } else if checks.approval.is_some() {
        "stale"
    } else if checks.overridden {
        "overridden"
    } else if checks.full.state == "pass"
        && checks.record.as_ref().is_some_and(|r| r.state != "pass")
    {
        if checks.record.as_ref().is_some_and(|r| r.state == "fail") {
            "fail"
        } else {
            "await-record"
        }
    } else {
        checks.full.state
    };
    Ok(state)
}
fn status(path: &Path, ticket: &[u8; 32], mut out: impl Write) -> Result<(), Failure> {
    let (checks, state) = connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| read_status(db, ticket))
    })?;
    write!(out, "{state}")?;
    let approval = checks.approval.as_ref();
    checks.full.write(&mut out, approval.map(|a| a.full))?;
    if let Some(r) = checks.record {
        write!(out, " {}", r.state)?;
        r.write(&mut out, approval.and_then(|a| a.record))?;
    }
    writeln!(out)?;
    Ok(out.flush()?)
}

// Own the selected inputs only for the duration of the operator command.
// The database snapshot ends before opening pack files.
struct Selected {
    objects: Objects,
    submission: Head,
    target: Head,
}

struct Ticket {
    format: Format,
    ready: td_db_client::wire::Ready,
    topic: String,
    tip: String,
    through: Id,
    against: String,
    result: Id,
    who: Vec<u8>,
    /// Its own commits are those after this one.
    source: Id,
    /// The branch whose snapshot it goes on: main, or an unlanded result.
    onto: stack::Name,
}

impl Ticket {
    /// A candidate that can be decided, since main is under it.
    fn load<T>(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
        check: impl FnOnce(&mut Db<'_>, Format, &stack::Lease) -> Result<T, Failure>,
    ) -> Result<(Self, Selected, T), Failure> {
        Self::select(admission, path, ticket, true, check)
    }

    /// A candidate that can be read: that, or one on another PR's result.
    fn view<T>(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
        check: impl FnOnce(&mut Db<'_>, Format, &stack::Lease) -> Result<T, Failure>,
    ) -> Result<(Self, Selected, T), Failure> {
        Self::select(admission, path, ticket, false, check)
    }

    fn select<T>(
        admission: &impl Reservations,
        path: &Path,
        ticket: &[u8; 32],
        decide: bool,
        check: impl FnOnce(&mut Db<'_>, Format, &stack::Lease) -> Result<T, Failure>,
    ) -> Result<(Self, Selected, T), Failure> {
        connect(|db| {
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let lease = stack::lease(db, ticket)?;
                if decide && !lease.current {
                    return Err(refs::Error::Stale.into());
                }
                let (inputs, selected) = Self::find(admission, db, objects, ticket, &lease)?;
                let format = inputs.format;
                let checked = check(db, format, &lease)?;
                Ok((inputs, selected, checked))
            })
        })
    }

    fn find(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        objects: Objects,
        ticket: &[u8; 32],
        lease: &stack::Lease,
    ) -> Result<(Self, Selected), Failure> {
        let (format, _) = current(db)?;
        let (target, onto) = stack::target(admission, db, format, lease)?;
        let mut result = None;
        let ready = db.ready;
        db.query("ticket", &[Arg::Value(Bytes(ticket))], |r| {
            let field = |i| {
                td_alloc::string_in(admission, text(&r, i)?)
                    .map_err(|_| Failure::Refs(refs::Error::Allocation))
            };
            let Some(Bytes(who)) = r.get(5) else {
                return Err(invalid().into());
            };
            result = Some(Self {
                ready,
                format,
                topic: field(0)?,
                tip: field(1)?,
                through: Id::from_hex(format, text(&r, 2)?).ok_or_else(invalid)?,
                against: field(3)?,
                result: Id::from_hex(format, text(&r, 4)?).ok_or_else(invalid)?,
                who: td_alloc::copy_vec(admission, who).map_err(|_| refs::Error::Allocation)?,
                source: Id::from_hex(format, text(&r, 6)?).ok_or_else(invalid)?,
                onto,
            });
            Ok(())
        })?;
        let inputs = result.ok_or_else(invalid)?;
        let submission =
            branch(admission, db, format, &inputs.topic)?.ok_or(Failure::MissingBranch)?;
        let selected = Selected {
            objects,
            submission,
            target,
        };
        Ok((inputs, selected))
    }

    fn pair(&self, selected: Selected) -> Result<Pair<'_>, Failure> {
        let format = self.format;
        Ok(Pair {
            ready: self.ready,
            tip: checked_tip(format, &self.topic, &self.tip, &selected.submission)?,
            onto: checked_tip(format, self.onto.as_str(), &self.against, &selected.target)?,
            floor: Some(self.source),
            objects: selected.objects,
            submission: selected.submission,
            target: selected.target,
        })
    }

    fn inspect(
        &self,
        admission: &impl Reservations,
        selected: Selected,
        command: &str,
        out: impl Write,
    ) -> Result<(), Failure> {
        let pair = self.pair(selected)?;
        let last = self.through;
        let expected = self.result;
        let who = td_git::object::Committer::parse(&self.who).ok_or_else(invalid)?;
        let mode = match command {
            "candidate-diff" => Landing::Diff,
            "candidate-diff-series" => Landing::Series,
            "candidate-bundle" => Landing::Bundle(who, expected),
            "candidate-series" => Landing::Commits(who, Some(expected)),
            _ => return Err(Failure::Usage),
        };
        render(admission, &pair, last, mode, out)
    }
}

#[cfg(test)]
mod tests {
    use super::is_draft;

    #[test]
    fn only_names_under_draft_are_drafts() {
        for (name, draft) in [
            ("refs/heads/draft/topic", true),
            ("refs/heads/draft/a/b", true),
            ("refs/heads/draft", false),
            ("refs/heads/drafts/topic", false),
            ("refs/heads/work/draft/topic", false),
            ("refs/heads/Draft/topic", false),
        ] {
            assert_eq!(is_draft(name), draft, "{name}");
        }
    }
}
