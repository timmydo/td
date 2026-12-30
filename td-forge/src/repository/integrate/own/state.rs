//! The state of the whole forge, for a key that may read the project
//! (DESIGN.md, "What an agent may read"). It writes nothing and takes no
//! lock, so that no push, check or landing waits for it.
use super::*;
use overrides::Utc;

/// A time in one word, `-` for none.
pub(super) struct At(pub(super) u64);

impl std::fmt::Display for At {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            0 => f.write_str("-"),
            ms => write!(f, "{:#}", Utc(ms)),
        }
    }
}

pub(super) fn short<E>(_: E) -> Failure {
    refs::Error::Allocation.into()
}

/// An enrolled builder. The store has the checks that it took, and the
/// marks of its connections when they last gave a sign of life.
pub(super) struct Machine {
    pub(super) name: SmallText<64>,
    ordinal: u64,
    capacity: u64,
    pub(super) seen_ms: u64,
    pub(super) running: u64,
}

impl Machine {
    pub(super) fn state(&self, now: u64) -> &'static str {
        match self.running {
            0 if now.saturating_sub(self.seen_ms) <= pool::FRESH_MS => "idle",
            0 => "away",
            _ => "busy",
        }
    }
}

/// Every builder, and the jobs that run on them.
pub(super) fn machines(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    root: &File,
) -> Result<(Vec<Machine>, Vec<[u8; 32]>), Failure> {
    let (mut all, mut jobs) = (Vec::new(), Vec::new());
    db.query("builders", &[], |r| {
        let ordinal = number(&r, 1)?;
        let machine = Machine {
            name: SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?,
            ordinal,
            capacity: number(&r, 4)?,
            seen_ms: pool::seen(root, ordinal)?,
            running: 0,
        };
        td_alloc::push_in(admission, &mut all, machine).map_err(short)
    })?;
    db.query("open_pool_jobs", &[], |r| {
        let ordinal = number(&r, 1)?;
        if let Some(machine) = all.iter_mut().find(|m: &&mut Machine| m.ordinal == ordinal) {
            machine.running += 1;
        }
        td_alloc::push_in(admission, &mut jobs, bytes(&r, 0)?).map_err(short)
    })?;
    Ok((all, jobs))
}

/// The latest move of main: a landing, or the owner's `set-main`.
struct Moved {
    how: &'static str,
    generation: u64,
    branch: String,
    tip: Id,
    at_ms: u64,
}

fn moved(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
) -> Result<Option<Moved>, Failure> {
    let mut last = None;
    db.query("last_landing", &[], |r| {
        last = Some(number(&r, 0)?);
        Ok(())
    })?;
    let copied = |name: &str| td_alloc::string_in(admission, name).map_err(short);
    let tip = |id: &str| Id::from_hex(format, id).ok_or_else(invalid);
    let mut landed = None;
    if let Some(before) = last.and_then(|g: u64| g.checked_sub(1)) {
        db.query("landed_after", &[Arg::Value(Uint(before))], |r| {
            let ticket: [u8; 32] = bytes(&r, 1)?;
            let moved = Moved {
                how: "landing",
                generation: number(&r, 0)?,
                branch: copied(text(&r, 2)?)?,
                tip: tip(text(&r, 8)?)?,
                at_ms: 0,
            };
            landed = Some((ticket, moved));
            Ok(())
        })?;
    }
    let mut latest = None;
    if let Some((ticket, mut moved)) = landed {
        standing::landed(db, &ticket, |by| {
            moved.at_ms = by.landed_ms;
            Ok(())
        })?;
        latest = Some(moved);
    }
    db.query("recent_main_sets", &[], |r| {
        let set = set_main::MainSet::parse(&r, 0)?;
        if latest
            .as_ref()
            .is_none_or(|m| m.generation < set.generation)
        {
            latest = Some(Moved {
                how: "set-main",
                generation: set.generation,
                branch: copied(set.branch)?,
                tip: tip(set.new)?,
                at_ms: set.at_ms,
            });
        }
        Ok(())
    })?;
    Ok(latest)
}

/// Read `f` in one snapshot, for a key that may read the project.
pub(super) fn read<T>(
    path: &Path,
    f: impl FnOnce(&mut Db<'_>, Format) -> Result<T, Failure>,
) -> Result<T, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            f(db, format)
        })
    })
}

pub(super) fn status(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let root = directory(path)?;
    let look = order::Look::new(admission, path)?;
    let policy = standing::policy(admission, path)?;
    let (pause, (machines, jobs), reviewers, last, mirrors) = read(path, |db, format| {
        Ok((
            standing::pause(db)?,
            machines(admission, db, &root)?,
            opinion::wanted::reviewers(admission, db)?,
            moved(admission, db, format)?,
            mirror::behind(admission, db, format)?,
        ))
    })?;
    let now = checks::timestamp_ms();
    let queue = &look.queue;
    writeln!(out, "# forge status at {}", At(now))?;
    writeln!(out, "main {}", queue.main)?;
    match last {
        None => writeln!(out, "main-moved none")?,
        Some(m) => writeln!(
            out,
            "main-moved by {} of {} to {} generation {} at {}",
            m.how,
            m.branch,
            m.tip,
            m.generation,
            At(m.at_ms)
        )?,
    }
    writeln!(
        out,
        "check-policy {} {} {}",
        queue.policy.version,
        queue.policy.scope.name(),
        Id::Sha256(queue.policy.suite)
    )?;
    let landing = match policy {
        _ if pause.paused => "paused",
        standing::Policy::Valid => "on",
        _ => "off",
    };
    write!(out, "landing {landing}")?;
    if pause.paused {
        let by = pause.actor.as_str();
        write!(out, " by {by} at {}", At(pause.at_ms))?;
    }
    writeln!(out)?;
    for mirror in &mirrors {
        let (landings, more) = mirror.landings();
        writeln!(
            out,
            "mirror {} {} behind {landings}{} since {}",
            mirror.name,
            mirror.state,
            if more { "+" } else { "" },
            At(mirror.since_ms)
        )?;
    }
    for wait in stalled::all(admission)? {
        writeln!(out, "waits {wait:#}")?;
    }
    writeln!(out, "update {}", restart::update())?;
    let store = crate::repository::schema_version().unwrap_or(0);
    writeln!(out, "runs {} store {store}", restart::running())?;
    let open = queue.items.iter();
    let open = open.filter(|i| i.disposition == "pending" && !is_draft(&i.name));
    let lined = look.marks.iter().filter(|m| m.place != Place::Out);
    writeln!(
        out,
        "branches open {} approved {} in-line {}",
        open.count(),
        look.marks.len(),
        lined.count()
    )?;
    writeln!(
        out,
        "checks running {} waiting {}",
        jobs.len(),
        look.plan.steps.len()
    )?;
    let count = |word| machines.iter().filter(|m| m.state(now) == word).count();
    writeln!(
        out,
        "builders idle {} busy {} away {}",
        count("idle"),
        count("busy"),
        count("away")
    )?;
    let online = reviewers.iter().filter(|r| r.online(now)).count();
    let reading: usize = reviewers.iter().map(|r| r.reading().count()).sum();
    writeln!(
        out,
        "reviewers online {online} away {} reading {reading}",
        reviewers.len() - online
    )?;
    Ok(out.flush()?)
}

/// A check that a builder took and has not reported.
struct Running {
    job: [u8; 32],
    builder: SmallText<64>,
    stage: SmallText<16>,
    since_ms: u64,
    topic: String,
    /// Those it covers, if it is of a group.
    group: Vec<group::Member>,
}

fn running(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    job: [u8; 32],
) -> Result<Option<Running>, Failure> {
    let key = [Arg::Value(Bytes(&job))];
    let mut taken = None;
    db.query("job_builder", &key, |r| {
        let name = SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?;
        taken = Some((name, number(&r, 3)?));
        Ok(())
    })?;
    let mut what = None;
    db.query("job_summary", &key, |r| {
        let topic = td_alloc::string_in(admission, text(&r, 3)?).map_err(short)?;
        what = Some((SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?, topic));
        Ok(())
    })?;
    let (Some((builder, since_ms)), Some((stage, topic))) = (taken, what) else {
        return Ok(None);
    };
    Ok(Some(Running {
        job,
        builder,
        stage,
        since_ms,
        topic,
        group: group::of_job(admission, db, &job)?,
    }))
}

/// Names as one word.
fn joined<'a>(names: impl Iterator<Item = &'a str>, out: &mut impl Write) -> io::Result<()> {
    let mut any = false;
    for name in names {
        write!(out, "{}{name}", if any { "," } else { "" })?;
        any = true;
    }
    match any {
        true => Ok(()),
        false => out.write_all(b"-"),
    }
}

pub(super) fn builders(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let root = directory(path)?;
    let (machines, checks, reviewers, pushes) = read(path, |db, _| {
        let (machines, jobs) = machines(admission, db, &root)?;
        let mut checks = Vec::new();
        for job in jobs {
            if let Some(check) = running(admission, db, job)? {
                td_alloc::push_in(admission, &mut checks, check).map_err(short)?;
            }
        }
        let reviewers = opinion::wanted::reviewers(admission, db)?;
        let mut pushes: Vec<(u64, String)> = Vec::new();
        if reviewers.iter().any(|r| r.reading().next().is_some()) {
            db.query("queue", &[], |r| {
                let push = number(&r, 1)?;
                if reviewers.iter().any(|r| r.reading().any(|n| n == push)) {
                    let name = td_alloc::string_in(admission, text(&r, 0)?).map_err(short)?;
                    td_alloc::push_in(admission, &mut pushes, (push, name)).map_err(short)?;
                }
                Ok(())
            })?;
        }
        Ok((machines, checks, reviewers, pushes))
    })?;
    let now = checks::timestamp_ms();
    writeln!(out, "# builder name state last-seen capacity running")?;
    for m in &machines {
        writeln!(
            out,
            "builder {} {} {} {} {}",
            m.name.as_str(),
            m.state(now),
            At(m.seen_ms),
            m.capacity,
            m.running
        )?;
    }
    writeln!(out, "# check builder stage since job branches")?;
    for c in &checks {
        write!(
            out,
            "check {} {} {} {} ",
            c.builder.as_str(),
            c.stage.as_str(),
            At(c.since_ms),
            Id::Sha256(c.job)
        )?;
        match c.group.is_empty() {
            true => joined(std::iter::once(c.topic.as_str()), &mut out)?,
            false => joined(c.group.iter().map(|m| m.topic.as_str()), &mut out)?,
        }
        writeln!(out)?;
    }
    writeln!(out, "# no-room builder free-gb needed-gb")?;
    for short in pool::short_of_room(admission, path)? {
        let name = short.name.as_str();
        writeln!(out, "no-room {name} {} {}", short.free, short.needed)?;
    }
    writeln!(
        out,
        "# main-check builder verdict commit contradicted-passes reuse"
    )?;
    pool::cleaned(path, |name, found| {
        let reuse = if found.off { "off" } else { "on" };
        writeln!(
            out,
            "main-check {name} {} {} {} {reuse}",
            found.verdict.word(),
            found.commit,
            found.contradicted
        )?;
        for step in found.names.lines() {
            writeln!(out, "    failed: {step}")?;
        }
        Ok(())
    })?;
    writeln!(out, "# reviewer name state last-asked reads")?;
    for r in &reviewers {
        let state = if r.online(now) { "online" } else { "away" };
        write!(
            out,
            "reviewer {} {state} {} ",
            r.name.as_str(),
            At(r.asked_ms)
        )?;
        // A push whose branch went on meanwhile has no name here.
        let named = |push| pushes.iter().find(|(n, _)| *n == push);
        joined(
            r.reading()
                .map(|push| named(push).map_or("another-push", |(_, name)| name.as_str())),
            &mut out,
        )?;
        writeln!(out)?;
    }
    Ok(out.flush()?)
}

/// An approval of the current candidate that is not in force any more.
struct Ended<'a> {
    item: &'a queue::Item,
    actor: SmallText<64>,
    at_ms: u64,
    why: &'static str,
    /// Who canceled it, and when.
    by: Option<(SmallText<64>, u64)>,
}

fn ended<'a>(db: &mut Db<'_>, item: &'a queue::Item) -> Result<Option<Ended<'a>>, Failure> {
    let Some(p) = &item.prepared else {
        return Ok(None);
    };
    let epoch = db.ready.store_epoch;
    let (mut last, mut first) = (None, true);
    db.query("consents_on", &[Arg::Value(Bytes(&p.ticket))], |r| {
        // The latest comes first.
        if !std::mem::take(&mut first) {
            return Ok(());
        }
        let word = text(&r, 2)?;
        let by = match word {
            "canceled" => {
                let actor = SmallText::copy(text(&r, 3)?).ok_or_else(invalid)?;
                Some((actor, number(&r, 4)?))
            }
            _ => None,
        };
        let same = bytes::<16>(&r, 5)? == epoch;
        if let Some(why) = standing::ended(word, same)? {
            last = Some(Ended {
                item,
                actor: SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?,
                at_ms: number(&r, 1)?,
                why,
                by,
            });
        }
        Ok(())
    })?;
    Ok(last)
}

pub(super) fn approvals(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let look = order::Look::new(admission, path)?;
    let items = &look.queue.items;
    let mark = |item: &queue::Item| look.marks.iter().any(|m| m.consent.topic == item.name);
    let (pushes, ended) = read(path, |db, _| {
        let (mut pushes, mut list) = (Vec::new(), Vec::new());
        for mark in &look.marks {
            let mut push = 0;
            let ticket = [Arg::Value(Bytes(&mark.consent.ticket))];
            db.query("exactness", &ticket, |r| {
                push = number(&r, 0)?;
                Ok(())
            })?;
            td_alloc::push_in(admission, &mut pushes, push).map_err(short)?;
        }
        for item in items.iter().filter(|item| !mark(item)) {
            if let Some(ended) = ended(db, item)? {
                td_alloc::push_in(admission, &mut list, ended).map_err(short)?;
            }
        }
        Ok((pushes, list))
    })?;
    writeln!(
        out,
        "# branch approval current-push approved-push by at place waits-for"
    )?;
    for (mark, push) in look.marks.iter().zip(pushes) {
        let c = &mark.consent;
        write!(
            out,
            "{} in-force {} {push} {} {}",
            c.topic,
            c.revision,
            c.actor.as_str(),
            At(c.at_ms)
        )?;
        place(Some(mark), &look.marks, &mut out)?;
        out.write_all(b" ")?;
        let item = items.iter().find(|i| i.name == c.topic);
        let state = item.map_or(mark.state, |i| review::status_of(i, Some(mark)).1);
        waits(&look, mark, state, &mut out)?;
        for taken in &c.unseen {
            let from = match taken.from.as_str() {
                "" => "another PR",
                from => from,
            };
            write!(out, "; it took commits of {from} since")?;
        }
        writeln!(out, "{}", item.map_or("", accepted))?;
    }
    for item in items {
        if let Some(asks) = asks(admission, path, item, &look)? {
            let accepted = accepted(item);
            writeln!(
                out,
                "{} asks {} - - - - {asks}{accepted}",
                item.name, item.revision
            )?;
        }
    }
    for e in &ended {
        let push = e.item.revision;
        write!(
            out,
            "{} ended {push} {push} {} {} - {}",
            e.item.name,
            e.actor.as_str(),
            At(e.at_ms),
            e.why
        )?;
        if let Some((actor, at_ms)) = &e.by {
            let by = standing::person(actor.as_str());
            write!(out, " by {by} at {}", At(*at_ms))?;
        }
        writeln!(out)?;
    }
    writeln!(
        out,
        "# A branch that is not listed as in-force has no approval in force"
    )?;
    Ok(out.flush()?)
}
