//! Each mirror consumes the same immutable landing log independently.
use super::*;
mod send;

fn transport(
    args: impl Iterator<Item = OsString>,
    mut save: impl FnMut(OsString) -> Result<(), Failure>,
) -> Result<[u8; 32], Failure> {
    let mut digest = Sha256::new();
    digest.update(b"td-forge receive-pack argv v1\0");
    program_args(args, |arg| {
        digest.update(&(arg.len() as u32).to_be_bytes());
        digest.update(arg.as_encoded_bytes());
        save(arg)
    })?;
    Ok(digest.finalize())
}

/// What moved main at a queued generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Entry {
    Landing,
    /// The owner set main to a branch that contains it.
    Forward,
    /// The owner set main to a branch that does not contain it.
    Rewrite,
}

/// One queued move of main: a landing's ticket or a set-main ID.
pub(super) struct Landing {
    pub(super) generation: u64,
    pub(super) ticket: [u8; 32],
    pub(super) against: Id,
    pub(super) result: Id,
    pub(super) entry: Entry,
}

/// The first moves of main after `after`, landings and the owner's
/// alike, in generation order: up to 32, or only the first with `one`.
pub(super) fn queued(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    after: u64,
    one: bool,
) -> Result<Vec<Landing>, Failure> {
    let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
    let mut items = Vec::new();
    let add = |items: &mut Vec<Landing>, item| {
        td_alloc::push_in(admission, items, item).map_err(|_| refs::Error::Allocation.into())
    };
    let (landings, against, result) = if one {
        ("next_landing", 2, 3)
    } else {
        ("landed_after", 7, 8)
    };
    db.query(landings, &[Arg::Value(Uint(after))], |r| {
        let item = Landing {
            generation: number(&r, 0)?,
            ticket: bytes(&r, 1)?,
            against: parse(text(&r, against)?)?,
            result: parse(text(&r, result)?)?,
            entry: Entry::Landing,
        };
        add(&mut items, item)
    })?;
    let sets = if one {
        "next_main_set"
    } else {
        "main_sets_after"
    };
    db.query(sets, &[Arg::Value(Uint(after))], |r| {
        let Some(Value::Bool(forward)) = r.get(4) else {
            return Err(invalid().into());
        };
        let item = Landing {
            generation: number(&r, 0)?,
            ticket: bytes(&r, if one { 1 } else { 8 })?,
            against: parse(text(&r, 2)?)?,
            result: parse(text(&r, 3)?)?,
            entry: if forward {
                Entry::Forward
            } else {
                Entry::Rewrite
            },
        };
        add(&mut items, item)
    })?;
    // Each page holds the first entries of its kind, so the first of the
    // merged list are the first of all.
    items.sort_unstable_by_key(|item| item.generation);
    items.truncate(if one { 1 } else { 32 });
    Ok(items)
}

/// A mirror's latest publication attempt. Times are milliseconds since
/// the epoch, 0 where none was recorded.
pub(super) struct Attempt {
    pub(super) outcome: &'static str,
    pub(super) started_ms: u64,
    pub(super) finished_ms: u64,
    /// The destination's main as the attempt saw it, if it saw one.
    pub(super) observed: Option<Id>,
    /// Why a `retry` failed, or "" when not recorded.
    pub(super) cause: &'static str,
}

pub(super) struct Mirror {
    binding: [u8; 32],
    restore: Option<[u8; 32]>,
    pub(super) confirmed: u64,
    /// When the destination confirmed `confirmed`, 0 if not recorded.
    pub(super) confirmed_ms: u64,
    pub(super) attempt: u64,
    pending: &'static str,
    pub(super) expected: Option<Id>,
    pub(super) next: Option<Landing>,
    pub(super) last: Option<Attempt>,
}

impl Mirror {
    fn read(
        admission: &impl Reservations,
        db: &mut Db<'_>,
        format: Format,
        name: &str,
    ) -> Result<Self, Failure> {
        let parse = |s: &str| Id::from_hex(format, s).ok_or_else(invalid);
        let mut entry = None;
        let epoch = db.ready.store_epoch;
        let store = db.ready.store_id;
        db.query("mirror", &[Arg::Value(Text(name))], |r| {
            let expected = match text(&r, 4)? {
                "-" => None,
                id => Some(parse(id)?),
            };
            let binding = bytes::<32>(&r, 0)?;
            let restore = (bytes::<16>(&r, 1)? != epoch).then(|| {
                let mut hash = Sha256::new();
                hash.update(b"td-forge mirror restore v1\0");
                hash.update(&store);
                hash.update(&epoch);
                hash.update(&binding);
                hash.update(name.as_bytes());
                hash.finalize()
            });
            entry = Some((
                number(&r, 2)?,
                Self {
                    binding,
                    restore,
                    confirmed: number(&r, 3)?,
                    confirmed_ms: number(&r, 6)?,
                    attempt: number(&r, 5)?,
                    pending: "pending",
                    expected,
                    next: None,
                    last: None,
                },
            ));
            Ok(())
        })?;
        let (first, mut mirror) = entry.ok_or(Failure::MissingMirror)?;
        if mirror.confirmed > 0 && (mirror.expected.is_none() || mirror.attempt == 0) {
            return Err(invalid().into());
        }
        if mirror.attempt > 0 {
            let mut state = None;
            db.query(
                "delivery",
                &[Arg::Value(Text(name)), Arg::Value(Uint(mirror.attempt))],
                |r| {
                    let (outcome, pending) = match text(&r, 0)? {
                        "sent" => ("sent", "pending"),
                        "observed" => ("observed", "pending"),
                        "diverged" => ("diverged", "diverged"),
                        "sending" => ("sending", "sending"),
                        "retry" => ("retry", "retry"),
                        "uncertain" => ("uncertain", "retry"),
                        "refused" => ("refused", "refused"),
                        _ => return Err(invalid().into()),
                    };
                    let cause = match text(&r, 4)? {
                        "" => "",
                        "transport" => "transport",
                        "declined" => "declined",
                        "local" => "local",
                        _ => return Err(invalid().into()),
                    };
                    let observed = match text(&r, 3)? {
                        "-" => None,
                        id => Some(parse(id)?),
                    };
                    state = Some((
                        pending,
                        Attempt {
                            outcome,
                            started_ms: number(&r, 1)?,
                            finished_ms: number(&r, 2)?,
                            observed,
                            cause,
                        },
                    ));
                    Ok(())
                },
            )?;
            let (pending, last) = state.ok_or_else(invalid)?;
            mirror.pending = pending;
            mirror.last = Some(last);
        }
        let after = mirror
            .confirmed
            .max(first.checked_sub(1).ok_or_else(invalid)?);
        mirror.next = queued(admission, db, format, after, true)?.pop();
        if let Some(next) = &mirror.next {
            if (mirror.confirmed == 0 && next.generation != first)
                || (mirror.expected != Some(next.against)
                    && (mirror.confirmed != 0 || mirror.expected.is_some()))
            {
                return Err(invalid().into());
            }
        }
        if mirror.next.is_none() && (mirror.confirmed == 0 || mirror.pending != "pending") {
            return Err(invalid().into());
        }
        Ok(mirror)
    }

    pub(super) fn state(&self) -> &'static str {
        if self.restore.is_some() {
            "restore"
        } else if self.next.is_some() {
            self.pending
        } else {
            "current"
        }
    }

    pub(super) fn interrupted(&self) -> bool {
        self.last.as_ref().is_some_and(|l| l.outcome == "uncertain")
    }

    fn show(&self, name: &str, mut out: impl Write) -> Result<(), Failure> {
        let state = self.state();
        write!(out, "{name} {state} {} ", self.confirmed)?;
        if let Some(id) = self.expected {
            write!(out, "{id} ")?;
        } else {
            write!(out, "- ")?;
        }
        if let Some(next) = &self.next {
            write!(
                out,
                "{} {} {} ",
                next.generation,
                Id::Sha256(next.ticket),
                next.result
            )?;
        } else {
            write!(out, "0 - - ")?;
        }
        write!(out, "{} {}", self.attempt, Id::Sha256(self.binding))?;
        if let Some(token) = self.restore {
            write!(out, " {}", Id::Sha256(token))?;
        }
        Ok(writeln!(out)?)
    }
}

/// The rows of a page, of names or of landings. `behind` counts one of these.
const PAGE: usize = 32;

/// A mirror and what main has that it did not confirm.
pub(super) struct Behind {
    pub(super) name: String,
    pub(super) state: &'static str,
    /// The last send has no known outcome and is over.
    pub(super) interrupted: bool,
    landings: usize,
    /// When main took the first of them, 0 if that is not recorded.
    pub(super) since_ms: u64,
}

impl Behind {
    /// How many landings, where a full page may not be all of them.
    pub(super) fn landings(&self) -> (usize, bool) {
        (self.landings, self.landings >= PAGE)
    }
}

/// Up to 32 names in order, after `after`.
fn names(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    after: &str,
) -> Result<Vec<String>, Failure> {
    let mut names = Vec::new();
    db.query("mirror_names", &[Arg::Value(Text(after))], |r| {
        let name = text(&r, 0)?;
        check_name(name).map_err(|_| invalid())?;
        let name = td_alloc::string_in(admission, name).map_err(|_| refs::Error::Allocation)?;
        td_alloc::push_in(admission, &mut names, name).map_err(|_| refs::Error::Allocation)?;
        Ok(())
    })?;
    Ok(names)
}

/// Every mirror by name, with how far it is behind main as recorded.
pub(super) fn behind(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
) -> Result<Vec<Behind>, Failure> {
    let mut all: Vec<Behind> = Vec::new();
    loop {
        let after = all.last().map_or("", |last| &last.name);
        let names = names(admission, db, after)?;
        let last = names.len() < PAGE;
        for name in names {
            let mirror = Mirror::read(admission, db, format, &name)?;
            let mut item = Behind {
                name,
                state: mirror.state(),
                interrupted: mirror.interrupted(),
                landings: 0,
                since_ms: 0,
            };
            if let Some(next) = &mirror.next {
                let after = next.generation.checked_sub(1).ok_or_else(invalid)?;
                item.landings = queued(admission, db, format, after, false)?.len();
                item.since_ms = moved_ms(db, next)?;
            }
            td_alloc::push_in(admission, &mut all, item).map_err(|_| refs::Error::Allocation)?;
        }
        if last {
            return Ok(all);
        }
    }
}

/// `behind`, in a snapshot of its own.
pub(super) fn lag(admission: &impl Reservations, path: &Path) -> Result<Vec<Behind>, Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            behind(admission, db, format)
        })
    })
}

/// When main took `entry`; a landing by hand has no time.
fn moved_ms(db: &mut Db<'_>, entry: &Landing) -> Result<u64, Failure> {
    let mut at_ms = 0;
    if entry.entry == Entry::Landing {
        standing::landed(db, &entry.ticket, |by| {
            at_ms = by.landed_ms;
            Ok(())
        })?;
    } else {
        db.query("main_set", &[Arg::Value(Bytes(&entry.ticket))], |r| {
            at_ms = number(&r, 7)?;
            Ok(())
        })?;
    }
    Ok(at_ms)
}

/// Whether no process sends to a mirror now.
pub(super) fn quiet(admission: &impl Reservations, path: &Path) -> Result<bool, Failure> {
    let root = directory(path)?;
    for mirror in lag(admission, path)?
        .iter()
        .filter(|m| m.state == "sending")
    {
        if send::held(&root, &mirror.name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(in crate::repository) fn check_name(name: &str) -> Result<(), Failure> {
    if name.len() > 64
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Failure::Usage);
    }
    Ok(())
}

fn list(
    admission: &impl Reservations,
    path: &Path,
    after: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    for (name, mirror) in page(admission, path, after, false)? {
        mirror.show(&name, &mut out)?;
    }
    Ok(out.flush()?)
}

pub(super) fn page(
    admission: &impl Reservations,
    path: &Path,
    after: &str,
    require_protection: bool,
) -> Result<Vec<(String, Mirror)>, Failure> {
    if !after.is_empty() {
        check_name(after)?;
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            if require_protection && !protected(db)? {
                return Err(invalid().into());
            }
            let mut page = Vec::new();
            for name in names(admission, db, after)? {
                let mirror = Mirror::read(admission, db, format, &name)?;
                td_alloc::push_in(admission, &mut page, (name, mirror))
                    .map_err(|_| refs::Error::Allocation)?;
            }
            Ok(page)
        })
    })
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    command: &str,
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let raw = args.next();
    let name = raw.as_deref().map(arg).transpose()?;
    if let Some(name) = name {
        check_name(name)?;
    }
    if command == "mirrors" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        return list(admission, path, name.unwrap_or(""), out);
    }
    let name = name.ok_or(Failure::Usage)?;
    if command == "mirror-log" {
        let after = match (args.next(), args.next()) {
            (None, None) => 0,
            (Some(n), None) => previous_number(arg(&n)?)?,
            _ => return Err(Failure::Usage),
        };
        return history(admission, path, name, after, out);
    }
    if command == "mirror-status" {
        if args.next().is_some() {
            return Err(Failure::Usage);
        }
        let mirror = connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                Mirror::read(admission, db, format, name)
            })
        })?;
        mirror.show(name, &mut out)?;
        return Ok(out.flush()?);
    }
    let bound = |args| {
        let mut argv = Vec::new();
        let binding = transport(args, |arg| {
            td_alloc::push_in(admission, &mut argv, arg).map_err(|_| refs::Error::Allocation.into())
        })?;
        Ok::<_, Failure>((argv, binding))
    };
    if matches!(command, "publish-queue" | "publish-live") {
        let delay = if command == "publish-live" {
            Some(args.next().ok_or(Failure::Usage)?)
        } else {
            None
        };
        let (argv, binding) = bound(args)?;
        let peer = send::Peer {
            path,
            name,
            argv: &argv,
            binding: &binding,
        };
        return match delay {
            Some(raw) => {
                let pass = || peer.batch(admission, None, true);
                schedule::repeat(command, Some(name), arg(&raw)?, pass)
            }
            None => peer.batch(admission, None, false),
        };
    }
    if command == "resume-mirror" {
        let raw = args.next().ok_or(Failure::Usage)?;
        let token = checks::digest(arg(&raw)?)?;
        let (argv, binding) = bound(args)?;
        return send::resume(admission, path, name, &token, &argv, &binding);
    }
    let (Some(ticket), Some(id)) = (args.next(), args.next()) else {
        return Err(Failure::Usage);
    };
    let ticket = checks::digest(arg(&ticket)?)?;
    let result = arg(&id)?;
    let algorithm = [Format::Sha1, Format::Sha256]
        .into_iter()
        .find(|f| Id::from_hex(*f, result).is_some())
        .ok_or(Failure::Usage)?;
    if matches!(command, "publish" | "publish-through") {
        let raw = args.next().ok_or(Failure::Usage)?;
        let prior = previous_number(arg(&raw)?)?;
        let (argv, binding) = bound(args)?;
        let peer = send::Peer {
            path,
            name,
            argv: &argv,
            binding: &binding,
        };
        if command == "publish-through" {
            return peer.batch(admission, Some((&ticket, result, prior)), false);
        }
        return peer.publish(admission, &ticket, result, prior, None);
    }
    let old = args.next().ok_or(Failure::Usage)?;
    let expected = arg(&old)?;
    if expected != "-" && Id::from_hex(algorithm, expected).is_none() {
        return Err(Failure::Usage);
    }
    let binding = transport(args, |_| Ok(()))?;
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let (format, _) = current(db)?;
        if algorithm != format {
            return Err(Failure::Usage);
        }
        let epoch = db.ready.store_epoch;
        apply(
            db,
            "add_mirror",
            &[
                Arg::Value(Text(name)),
                Arg::Value(Bytes(&binding)),
                Arg::Value(Bytes(&epoch)),
                Arg::Value(Bytes(&ticket)),
                Arg::Value(Text(result)),
                Arg::Value(Text(expected)),
            ],
        )
    })
}

fn history(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    mut after: u64,
    mut out: impl Write,
) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let end = Mirror::read(admission, db, format, name)?.attempt;
            while after < end {
                let previous = after;
                let mut rows = Vec::new();
                db.query(
                    "delivery_log",
                    &[Arg::Value(Text(name)), Arg::Value(Uint(after))],
                    |r| {
                        after = number(&r, 0)?;
                        let row = (
                            after,
                            bytes::<32>(&r, 1)?,
                            td_alloc::string_in(admission, text(&r, 2)?)
                                .map_err(|_| refs::Error::Allocation)?,
                            td_alloc::string_in(admission, text(&r, 3)?)
                                .map_err(|_| refs::Error::Allocation)?,
                        );
                        td_alloc::push_in(admission, &mut rows, row)
                            .map_err(|_| refs::Error::Allocation)?;
                        Ok(())
                    },
                )?;
                if after <= previous {
                    return Err(invalid().into());
                }
                for (attempt, ticket, outcome, observed) in rows {
                    let generation = entry_generation(db, &ticket)?;
                    writeln!(
                        out,
                        "{attempt} {generation} {} {outcome} {observed}",
                        Id::Sha256(ticket)
                    )?;
                }
            }
            Ok(())
        })
    })?;
    Ok(out.flush()?)
}

/// The generation of the landing or move of main a delivery names.
fn entry_generation(db: &mut Db<'_>, ticket: &[u8; 32]) -> Result<u64, Failure> {
    let mut generation = None;
    db.query("landed", &[Arg::Value(Bytes(ticket))], |r| {
        generation = Some(number(&r, 0)?);
        Ok(())
    })?;
    if generation.is_none() {
        db.query("main_set", &[Arg::Value(Bytes(ticket))], |r| {
            generation = Some(number(&r, 0)?);
            Ok(())
        })?;
    }
    generation.ok_or_else(|| invalid().into())
}
