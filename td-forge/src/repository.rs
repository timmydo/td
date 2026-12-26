//! One td-db store per repository, with immutable packs on local disk.
use super::{directory, invalid, timed, Failure};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use td_alloc::{format_into, Reservations};
use td_db_client::wire::{Arg, CallIn, Row};
use td_db_types::Value::{self, Bytes, Text, Uint};
use td_git::pack::Id;
use td_git::refs::{self, Change, Table, MAX_CHANGES};
use td_git::Format;
use td_primitives::sha::{Digest, Sha256};

pub(super) mod checks;
mod db;
pub(super) mod integrate;
pub(super) mod issues;
pub(super) mod keys;
mod objects;
mod receive;
pub(super) mod ssh;
pub(super) mod triage;
use db::{connect, Db};
pub(crate) use db::{schema_version, SCHEMA};
pub(crate) use objects::room::Room;
use objects::{Objects, Pack};
pub(super) use receive::receive;

fn text<'a>(row: &Row<'a>, i: usize) -> Result<&'a str, Failure> {
    match row.get(i) {
        Some(Text(t)) => Ok(t),
        _ => Err(invalid().into()),
    }
}

fn number(row: &Row<'_>, i: usize) -> Result<u64, Failure> {
    match row.get(i) {
        Some(Uint(n)) => Ok(n),
        _ => Err(invalid().into()),
    }
}

fn algorithm(name: &str) -> Result<Format, Failure> {
    match name {
        "sha1" => Ok(Format::Sha1),
        "sha256" => Ok(Format::Sha256),
        _ => Err(Failure::Usage),
    }
}

pub(super) fn init(path: &Path, format: &str) -> Result<(), Failure> {
    algorithm(format)?;
    connect(|db| {
        let mut existing = false;
        db.query("current", &[], |_| {
            existing = true;
            Ok(())
        })?;
        if existing {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        Objects::open(path, &db.ready.store_id, true)?;
        let init = db.statement("initialize")?;
        if !db.txn(&[CallIn {
            statement: init,
            args: &[Arg::Value(Text(format))],
        }])? {
            return Err(refs::Error::Stale.into());
        }
        Ok(())
    })
}

fn current(db: &mut Db<'_>) -> Result<(Format, u64), Failure> {
    let mut state = None;
    db.query("current", &[], |row| {
        state = Some((algorithm(text(&row, 0)?)?, number(&row, 1)?));
        Ok(())
    })?;
    state.ok_or_else(|| io::Error::other("uninitialized repository").into())
}

fn state(db: &mut Db<'_>, admission: &impl Reservations) -> Result<(Format, u64, Table), Failure> {
    let (format, generation) = current(db)?;
    Ok((format, generation, heads(db, admission, format)?))
}

fn heads(db: &mut Db<'_>, admission: &impl Reservations, format: Format) -> Result<Table, Failure> {
    let mut refs = Table::new(format);
    db.query("heads", &[], |r| {
        let id = Id::from_hex(format, text(&r, 1)?).ok_or_else(invalid)?;
        refs.load(admission, text(&r, 0)?, id)?;
        Ok(())
    })?;
    Ok(refs)
}

pub(crate) const MAX_INCREMENTS: usize = 64;

struct Head {
    integrated: Option<Id>,
    id: Id,
    digest: [u8; 32],
    series: u64,
    parts: Vec<[u8; 32]>,
    bases: Vec<Id>,
    /// Its last commits are of PRs that have not landed: no branch has it.
    unlanded: bool,
}

impl Head {
    /// An owned copy, for work that outlives the caller.
    fn copy_in(&self, admission: &impl Reservations) -> Result<Self, Failure> {
        let (mut parts, mut bases) = (Vec::new(), Vec::new());
        td_alloc::extend_from_slice_in(admission, &mut parts, &self.parts)
            .and_then(|()| td_alloc::extend_from_slice_in(admission, &mut bases, &self.bases))
            .map_err(td_git::pack::Error::from)?;
        Ok(Self {
            integrated: self.integrated,
            parts,
            bases,
            ..*self
        })
    }
}

/// A branch as one session saw it. Lists of refs hold main first.
struct Ref {
    name: String,
    head: Head,
}

fn bytes<const N: usize>(row: &Row<'_>, i: usize) -> Result<[u8; N], Failure> {
    let Some(Bytes(data)) = row.get(i) else {
        return Err(invalid().into());
    };
    Ok(data.try_into().map_err(|_| invalid())?)
}

fn branch(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    name: &str,
) -> Result<Option<Head>, Failure> {
    read_head(admission, db, format, name, None)
}

#[derive(Clone, Copy)]
enum Historical {
    Submission(u64),
    Landing(u64),
}

fn read_head(
    admission: &impl Reservations,
    db: &mut Db<'_>,
    format: Format,
    name: &str,
    at: Option<Historical>,
) -> Result<Option<Head>, Failure> {
    let mut tip = None;
    let load = |row: Row<'_>| {
        let series = number(&row, 2)?;
        let integrated = if at.is_none() {
            match text(&row, 3)? {
                "-" => None,
                value => Some(Id::from_hex(format, value).ok_or_else(invalid)?),
            }
        } else {
            None
        };
        tip = Some(Head {
            integrated,
            id: Id::from_hex(format, text(&row, 0)?).ok_or_else(invalid)?,
            digest: bytes(&row, 1)?,
            series,
            parts: Vec::new(),
            bases: Vec::new(),
            unlanded: false,
        });
        Ok(())
    };
    let name = Arg::Value(Text(name));
    let through = match at {
        Some(Historical::Submission(g)) => {
            db.query("submission", &[Arg::Value(Uint(g)), name], load)?;
            g
        }
        Some(Historical::Landing(g)) => {
            db.query("main_at", &[Arg::Value(Uint(g))], load)?;
            g
        }
        None => {
            db.query("branch", &[name], load)?;
            u64::MAX
        }
    };
    if let Some(head) = tip.as_mut().filter(|h| h.series != 0) {
        let mut last = None;
        db.query(
            "parts",
            &[Arg::Value(Uint(head.series)), Arg::Value(Uint(through))],
            |row| {
                let old = Id::from_hex(format, text(&row, 1)?).ok_or_else(invalid)?;
                let new = Id::from_hex(format, text(&row, 2)?).ok_or_else(invalid)?;
                if head.parts.len() == MAX_INCREMENTS
                    || bytes(&row, 3)? != head.digest
                    || last.is_some_and(|id| old != id)
                    || old == new
                {
                    return Err(invalid().into());
                }
                last = Some(new);
                td_alloc::push_in(admission, &mut head.bases, old)
                    .map_err(|_| refs::Error::Allocation)?;
                td_alloc::push_in(admission, &mut head.parts, bytes(&row, 0)?)
                    .map_err(|_| refs::Error::Allocation)?;
                Ok(())
            },
        )?;
        if last != Some(head.id) {
            return Err(invalid().into());
        }
    }
    Ok(tip)
}

type Edit<'a> = Change<'a, (Id, Pack)>;

fn submittable(name: &str) -> bool {
    refs::valid_branch(name)
        && !matches!(
            name.strip_prefix("refs/heads/")
                .and_then(|b| b.split('/').next()),
            Some("main" | "refs")
        )
}

pub(super) fn fork(
    admission: &impl Reservations,
    path: &Path,
    source: &str,
    expected: &str,
    name: &str,
) -> Result<(), Failure> {
    if !refs::valid_branch(source) || !submittable(name) {
        return Err(Failure::BadBranch);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        let advance = db.statement("advance")?;
        let fork = db.statement("fork")?;
        for _ in 0..32 {
            let (previous, incremental) = db.snapshot(|db| {
                let (format, generation, refs) = state(db, admission)?;
                let id = Id::from_hex(format, expected).ok_or(refs::Error::Invalid)?;
                refs.check(&[Change {
                    name,
                    old: None,
                    new: Some((id, ())),
                }])?;
                let head = branch(admission, db, format, source)?.ok_or(Failure::MissingBranch)?;
                if head.id != id {
                    return Err(refs::Error::Stale.into());
                }
                Ok((generation, head.series != 0))
            })?;
            // Preserve the original increment generations but give
            // each writer its own series from the moment it forks.
            let generation = previous.checked_add(1).ok_or_else(invalid)?;
            let series = if incremental { generation } else { 0 };
            if db.txn(&[
                CallIn {
                    statement: advance,
                    args: &[Arg::Value(Uint(previous))],
                },
                CallIn {
                    statement: fork,
                    args: &[
                        Arg::Value(Uint(generation)),
                        Arg::Value(Text(source)),
                        Arg::Value(Text(expected)),
                        Arg::Value(Text(name)),
                        Arg::Value(Uint(series)),
                    ],
                },
            ])? {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })
}

#[derive(Clone, Copy)]
enum Origin<'a> {
    Operator,
    Receive,
    Agent(ssh::Submission<'a>),
}

// Every segment is a nonempty pack. A zero length omits registration.
fn segment_args(segment: Option<&([u8; 32], u64)>) -> Result<[Arg<'_>; 2], Failure> {
    match segment {
        None => Ok([Arg::Value(Bytes(&[0; 32])), Arg::Value(Uint(0))]),
        Some((_, 0)) => Err(invalid().into()),
        Some((digest, size)) => Ok([Arg::Value(Bytes(digest)), Arg::Value(Uint(*size))]),
    }
}

fn commit(
    db: &mut Db<'_>,
    previous: u64,
    origin: Origin<'_>,
    changes: &[Edit<'_>],
) -> Result<bool, Failure> {
    let seeded = matches!(origin, Origin::Agent(a) if a.seed.is_some());
    let generation = previous
        .checked_add(if seeded { 2 } else { 1 })
        .ok_or_else(invalid)?;
    let received = match origin {
        Origin::Operator => false,
        Origin::Receive | Origin::Agent(_) if matches!(changes, [c] if c.new.is_some()) => true,
        // An agent may delete one branch it could write.
        Origin::Agent(_) if !seeded && matches!(changes, [c] if c.old.is_some()) => false,
        Origin::Receive | Origin::Agent(_) => return Err(invalid().into()),
    };
    let guard = [Arg::Value(Uint(previous))];
    let first = CallIn {
        statement: db.statement("advance")?,
        args: &guard,
    };
    let mut calls = [first; MAX_CHANGES + 1];
    let mut args = [[Arg::Value(Value::Null); 10]; MAX_CHANGES];
    let mut ids = [[[0u8; 64]; 2]; MAX_CHANGES];
    let publish = db.statement("publish")?;
    let extend = db.statement("extend")?;
    let remove = db.statement("remove")?;
    for (pos, (((c, slot), fields), [old, new])) in changes
        .iter()
        .zip(calls.iter_mut().skip(1))
        .zip(&mut args)
        .zip(&mut ids)
        .enumerate()
    {
        let parent = match origin {
            Origin::Agent(ssh::Submission {
                seed: Some(seed), ..
            }) => Some(seed.id),
            _ => c.old,
        };
        let old = match parent {
            Some(id) => format_into(old, format_args!("{id}")).map_err(|_| invalid())?,
            None => "-",
        };
        let [g, i, name, prev, tip, digest, size, root_or_received, tail @ ..] = fields;
        *g = Arg::Value(Uint(generation));
        *i = Arg::Value(Uint(pos as u64));
        *name = Arg::Value(Text(c.name));
        *prev = Arg::Value(Text(old));
        *slot = if let Some((id, pack)) = &c.new {
            *tip = Arg::Value(Text(
                format_into(new, format_args!("{id}")).map_err(|_| invalid())?,
            ));
            *digest = Arg::Value(Bytes(&pack.digest));
            *size = Arg::Value(Uint(pack.size));
            if let Some(extension) = &pack.extension {
                let [prior, series] = tail;
                // Only receive-pack can start a series, one per generation.
                if !received || pack.segment.is_some() {
                    return Err(invalid().into());
                }
                *root_or_received = Arg::Value(Bytes(&extension.root));
                let inherited = if seeded && extension.series != 0 {
                    generation - 1
                } else {
                    extension.series
                };
                *prior = Arg::Value(Uint(inherited));
                *series = Arg::Value(Uint(if extension.series == 0 {
                    generation
                } else {
                    inherited
                }));
                CallIn {
                    statement: extend,
                    args: fields,
                }
            } else {
                if !received && pack.segment.is_some() {
                    return Err(invalid().into());
                }
                *root_or_received = Arg::Value(Value::Bool(received));
                *tail = segment_args(pack.segment.as_ref())?;
                CallIn {
                    statement: publish,
                    args: fields,
                }
            }
        } else {
            CallIn {
                statement: remove,
                args: fields.get(..4).ok_or_else(invalid)?,
            }
        };
    }
    if let Origin::Agent(agent) = origin {
        let [change] = changes else {
            return Err(invalid().into());
        };
        let [guard, write, ..] = calls;
        agent.commit(db, generation, change, guard, write)
    } else {
        db.txn(calls.get(..=changes.len()).ok_or_else(invalid)?)
    }
}

pub(super) fn update(
    admission: &(impl Reservations + Sync),
    path: &Path,
    mut args: impl Iterator<Item = OsString>,
) -> Result<(), Failure> {
    let mut triples = [const { None }; MAX_CHANGES];
    let mut count = 0;
    while let Some(name) = args.next() {
        let slot = triples.get_mut(count).ok_or(refs::Error::Limit)?;
        *slot = Some((
            name,
            args.next().ok_or(Failure::Usage)?,
            args.next().ok_or(Failure::Usage)?,
        ));
        count += 1;
    }
    if count == 0 {
        return Err(Failure::Usage);
    }
    let mut plan = [Change {
        name: "",
        old: None,
        new: None,
    }; MAX_CHANGES];
    let plan = plan.get_mut(..count).ok_or(Failure::Usage)?;
    let (ready, objects, format) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        let ((format, _, refs), protected) =
            db.snapshot(|db| Ok((state(db, admission)?, integrate::protected(db)?)))?;
        for (change, (name, old, bundle)) in plan.iter_mut().zip(triples.iter().flatten()) {
            let old = old.to_str().ok_or(refs::Error::Invalid)?;
            *change = Change {
                name: name.to_str().ok_or(refs::Error::Invalid)?,
                old: if old == "-" {
                    None
                } else {
                    Some(Id::from_hex(format, old).ok_or(refs::Error::Invalid)?)
                },
                new: (bundle != "-").then_some(Path::new(bundle)),
            };
        }
        refs.preflight(plan)?;
        if protected && plan.iter().any(|c| c.name == "refs/heads/main") {
            return Err(refs::Error::Stale.into());
        }
        Ok((db.ready, objects, format))
    })?;

    // Hold neither a database snapshot nor a connection during verification.
    let mut batch = [Change {
        name: "",
        old: None,
        new: None,
    }; MAX_CHANGES];
    let edits = batch.get_mut(..count).ok_or(Failure::Usage)?;
    for (dest, c) in edits.iter_mut().zip(plan) {
        *dest = Change {
            name: c.name,
            old: c.old,
            new: c
                .new
                .map(|p| objects.install(admission, p, format, c.name))
                .transpose()?,
        };
    }
    publish(admission, ready, format, Origin::Operator, edits, None)
}

fn publish(
    admission: &impl Reservations,
    ready: td_db_client::wire::Ready,
    format: Format,
    origin: Origin<'_>,
    edits: &[Edit<'_>],
    checkpoint: Option<(&str, objects::Extension)>,
) -> Result<(), Failure> {
    connect(|db| {
        if ready.store_id != db.ready.store_id || ready.store_epoch != db.ready.store_epoch {
            return Err(io::Error::other("database changed during import").into());
        }
        for _ in 0..32 {
            let (algorithm, generation, refs) = db.snapshot(|db| {
                let state = state(db, admission)?;
                // The transaction guards this generation, including on retries.
                if let Some((name, prior)) = checkpoint {
                    let head = branch(admission, db, format, name)?.ok_or(refs::Error::Stale)?;
                    if head.digest != prior.root || head.series != prior.series {
                        return Err(refs::Error::Stale.into());
                    }
                }
                Ok(state)
            })?;
            if algorithm != format {
                return Err(invalid().into());
            }
            refs.check(edits)?;
            if commit(db, generation, origin, edits)? {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    })
}

pub(super) fn submissions(
    path: &Path,
    topic: Option<&str>,
    mut out: impl Write,
) -> Result<(), Failure> {
    if topic.is_some_and(|name| !submittable(name)) {
        return Err(Failure::BadBranch);
    }
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            current(db)?;
            if let Some(name) = topic {
                let mut after = 0;
                loop {
                    let mut count = 0;
                    let args = [Arg::Value(Text(name)), Arg::Value(Uint(after))];
                    db.query("submissions", &args, |row| {
                        count += 1;
                        after = number(&row, 0)?;
                        writeln!(out, "{after} {} {}", text(&row, 1)?, text(&row, 2)?)?;
                        Ok(())
                    })?;
                    // The submissions limit spans all query continuations.
                    if count < 64 {
                        return Ok(());
                    }
                }
            }
            let mut count = 0;
            db.query("inbox", &[], |row| {
                if count == refs::MAX_BRANCHES {
                    return Err(refs::Error::Limit.into());
                }
                count += 1;
                writeln!(
                    out,
                    "{} {} {}",
                    number(&row, 0)?,
                    text(&row, 1)?,
                    text(&row, 2)?
                )?;
                Ok(())
            })
        })
    })?;
    Ok(out.flush()?)
}

pub(super) fn list(path: &Path, history: bool, mut out: impl Write) -> Result<(), Failure> {
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (_, generation) = current(db)?;
            if history {
                // The query limit spans continuations. Fit whole generations.
                let mut after = 0u64;
                while after < generation {
                    let through = after
                        .saturating_add(256 / MAX_CHANGES as u64)
                        .min(generation);
                    let args = [Arg::Value(Uint(after)), Arg::Value(Uint(through))];
                    db.query("history", &args, |row| {
                        writeln!(
                            out,
                            "{} {} {} {}",
                            number(&row, 0)?,
                            text(&row, 1)?,
                            text(&row, 2)?,
                            text(&row, 3)?
                        )?;
                        Ok(())
                    })?;
                    after = through;
                }
                Ok(())
            } else {
                let mut count = 0;
                db.query("heads", &[], |row| {
                    if count == refs::MAX_BRANCHES {
                        return Err(refs::Error::Limit.into());
                    }
                    count += 1;
                    writeln!(out, "{} {}", text(&row, 1)?, text(&row, 0)?)?;
                    Ok(())
                })
            }
        })
    })?;
    Ok(out.flush()?)
}

fn selected(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    at: Option<u64>,
) -> Result<(Objects, Format, Head), Failure> {
    if !refs::valid_branch(name) {
        return Err(Failure::BadBranch);
    }
    connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let head = read_head(admission, db, format, name, at.map(Historical::Submission))?
                .ok_or(if at.is_some() {
                    Failure::MissingSubmission
                } else {
                    Failure::MissingBranch
                })?;
            Ok((objects, format, head))
        })
    })
}

pub(super) struct Pin<'a> {
    name: &'a str,
    revision: u64,
    tip: &'a str,
}

impl<'a> Pin<'a> {
    pub(super) fn parse(
        name: &'a std::ffi::OsStr,
        pin: &'a std::ffi::OsStr,
    ) -> Result<Self, Failure> {
        let name = name
            .to_str()
            .filter(|s| submittable(s))
            .ok_or(Failure::BadBranch)?;
        let (revision, tip) = pin
            .to_str()
            .and_then(|s| s.split_once(':'))
            .ok_or(Failure::Usage)?;
        if Id::from_hex(Format::Sha1, tip).is_none() && Id::from_hex(Format::Sha256, tip).is_none()
        {
            return Err(Failure::Usage);
        }
        Ok(Self {
            name,
            revision: revision_number(revision)?,
            tip,
        })
    }

    pub(super) fn parse_id(&self, s: &str) -> Result<Id, Failure> {
        let format = if self.tip.len() == 40 {
            Format::Sha1
        } else {
            Format::Sha256
        };
        Id::from_hex(format, s).ok_or(Failure::Usage)
    }

    fn require_active(&self, db: &mut Db<'_>) -> Result<(), Failure> {
        let mut found = false;
        db.query(
            "active_submission",
            &[
                Arg::Value(Text(self.name)),
                Arg::Value(Uint(self.revision)),
                Arg::Value(Text(self.tip)),
            ],
            |_| {
                found = true;
                Ok(())
            },
        )?;
        if !found {
            return Err(Failure::MissingSubmission);
        }
        Ok(())
    }

    fn require_event(&self, db: &mut Db<'_>) -> Result<(), Failure> {
        let mut found = false;
        db.query(
            "submission",
            &[Arg::Value(Uint(self.revision)), Arg::Value(Text(self.name))],
            |row| {
                found = text(&row, 0)? == self.tip;
                Ok(())
            },
        )?;
        if !found {
            return Err(Failure::MissingSubmission);
        }
        Ok(())
    }
}

fn previous_number(s: &str) -> Result<u64, Failure> {
    if s == "0" {
        Ok(0)
    } else {
        revision_number(s)
    }
}

fn revision_number(s: &str) -> Result<u64, Failure> {
    if s.starts_with('0') || !s.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(Failure::Usage);
    }
    s.parse().map_err(|_| Failure::Usage)
}

fn revision<'a>(
    admission: &impl Reservations,
    path: &Path,
    name: &'a str,
    expected: &'a str,
) -> Result<(td_git::Tip<'a>, Objects, Head), Failure> {
    let (at, expected) = match expected.split_once(':') {
        Some((number, tip)) => (Some(revision_number(number)?), tip),
        None => (None, expected),
    };
    let (objects, format, head) = timed("select", || selected(admission, path, name, at))?;
    if at.is_some() && Id::from_hex(format, expected) != Some(head.id) {
        return Err(Failure::MissingSubmission);
    }
    Ok((checked_tip(format, name, expected, &head)?, objects, head))
}

fn checked_tip<'a>(
    format: Format,
    name: &'a str,
    expected: &'a str,
    head: &Head,
) -> Result<td_git::Tip<'a>, Failure> {
    if Id::from_hex(format, expected) != Some(head.id) {
        return Err(Failure::StaleTip);
    }
    Ok(td_git::Tip::from_ref(format, expected, name).ok_or_else(invalid)?)
}

pub(super) enum Review {
    Base,
    Overlap,
}

type Reader<'a, A> = td_git::pack::Reader<'a, A, fn(Format, &[u8]) -> Id>;

struct Pair<'a> {
    ready: td_db_client::wire::Ready,
    objects: Objects,
    submission: Head,
    tip: td_git::Tip<'a>,
    target: Head,
    onto: td_git::Tip<'a>,
    /// The commits up to this one are on the target already.
    floor: Option<Id>,
}

impl Pair<'_> {
    fn inspect<A: Reservations, T>(
        &self,
        admission: &A,
        run: impl FnOnce(&mut Reader<'_, A>, &mut Reader<'_, A>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.objects
            .inspect(admission, &self.submission, self.tip, |reader| {
                self.objects
                    .inspect(admission, &self.target, self.onto, |other| {
                        if let Some(id) = self.floor {
                            reader.replay_after(id)?;
                        }
                        run(reader, other)
                    })
            })
    }

    fn candidate_suffix(
        &self,
        admission: &impl Reservations,
        mode: &Landing<'_>,
        last: Id,
    ) -> Result<Option<objects::Suffix<'_>>, Failure> {
        let Landing::Bundle(_, expected) = mode else {
            return Ok(None);
        };
        // A prefix can stop inside a push. Only the entire tip can
        // use all increments following the pinned target.
        if last != self.submission.id || *expected != last {
            return Ok(None);
        }
        self.objects
            .suffix(admission, &self.submission, self.tip, self.target.id)
    }
}

fn select_pair<'a>(
    admission: &impl Reservations,
    path: &Path,
    topic: (&'a str, &'a str),
    target: (&'a str, &'a str),
    active: Option<&Pin<'_>>,
) -> Result<Pair<'a>, Failure> {
    select_with(admission, path, topic, target, active, |_| Ok(())).map(|(pair, ())| pair)
}

fn select_with<'a, T>(
    admission: &impl Reservations,
    path: &Path,
    (topic, expected): (&'a str, &'a str),
    (target, against): (&'a str, &'a str),
    active: Option<&Pin<'_>>,
    read: impl FnOnce(&mut Db<'_>) -> Result<T, Failure>,
) -> Result<(Pair<'a>, T), Failure> {
    if !refs::valid_branch(topic) || !refs::valid_branch(target) {
        return Err(Failure::BadBranch);
    }
    let (ready, objects, format, submission, upstream, info) = timed("select", || {
        connect(|db| {
            let objects = Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                let (format, _) = current(db)?;
                if let Some(pin) = active {
                    pin.require_active(db)?;
                }
                let submission =
                    branch(admission, db, format, topic)?.ok_or(Failure::MissingBranch)?;
                let upstream =
                    branch(admission, db, format, target)?.ok_or(Failure::MissingBranch)?;
                Ok((db.ready, objects, format, submission, upstream, read(db)?))
            })
        })
    })?;
    let tip = checked_tip(format, topic, expected, &submission)?;
    let onto = checked_tip(format, target, against, &upstream)?;
    Ok((
        Pair {
            floor: submission.integrated.filter(|_| target == integrate::MAIN),
            ready,
            objects,
            submission,
            tip,
            target: upstream,
            onto,
        },
        info,
    ))
}

pub(super) fn review(
    admission: &impl Reservations,
    path: &Path,
    topic: (&str, &str),
    target: (&str, &str),
    mode: Review,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut paths = Vec::new();
    let pair = select_pair(admission, path, topic, target, None)?;
    let base = pair.inspect(admission, |reader, other| match mode {
        Review::Base => Ok(Some(timed("review-base", || reader.review_base(other))?)),
        Review::Overlap => {
            timed("review-overlap", || {
                reader.review_overlap(other, &mut paths)
            })?;
            Ok(None)
        }
    })?;
    if let Some(base) = base {
        writeln!(out, "{base}")?;
    } else {
        out.write_all(&paths)?;
    }
    Ok(out.flush()?)
}

impl From<td_git::pack::ReplayError> for Failure {
    fn from(e: td_git::pack::ReplayError) -> Self {
        use td_git::pack::ReplayError;
        match e {
            ReplayError::Invalid(e) => Self::Pack(e),
            ReplayError::CandidateMismatch => Self::CandidateMismatch,
            ReplayError::ExtraHeaders(id) => Self::ExtraHeaders(id),
            ReplayError::NoSelection => Self::NoSelection,
            ReplayError::Conflict { commit, path } => Self::Conflict(commit, path),
        }
    }
}

pub(super) enum Landing<'a> {
    Commits(td_git::object::Committer<'a>, Option<Id>),
    Bundle(td_git::object::Committer<'a>, Id),
    Trees,
    Diff,
    Series,
}
pub(super) fn landing(
    admission: &impl Reservations,
    path: &Path,
    pin: Pin<'_>,
    target: (&str, &str),
    through: &str,
    mode: Landing<'_>,
    out: impl Write,
) -> Result<(), Failure> {
    let last = pin.parse_id(through)?;
    let pair = select_pair(admission, path, (pin.name, pin.tip), target, Some(&pin))?;
    render(admission, &pair, last, mode, out)
}

fn render(
    admission: &impl Reservations,
    pair: &Pair<'_>,
    last: Id,
    mode: Landing<'_>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let mut commits = Vec::new();
    let mut steps = Vec::new();
    let mut bytes = Vec::new();
    if let Some(suffix) = pair.candidate_suffix(admission, &mode, last)? {
        // Release both readers before assembling the pinned suffix.
        let base = pair.inspect(admission, |topic, onto| Ok(topic.review_base(onto)?))?;
        if base != pair.target.id {
            return Err(invalid().into());
        }
        let mut buf = [0; 256];
        let header = td_git::pack::candidate_header(&mut buf, pair.tip.format(), base, last)?;
        return timed("landing-bundle-reuse", || {
            suffix.send(admission, header.as_bytes(), &mut out)
        });
    }
    pair.inspect(admission, |topic, onto| {
        match mode {
            Landing::Commits(who, _) => timed("landing-series", || {
                topic
                    .landing_series(onto, last, who, &mut commits)
                    .map(|_| ())
            }),
            Landing::Bundle(who, expected) => timed("landing-bundle", || {
                topic.landing_bundle(onto, last, who, expected, &mut bytes)
            }),
            Landing::Trees => timed("replay", || topic.landing_trees(onto, last, &mut steps)),
            Landing::Series => timed("landing-diff-series", || {
                topic.landing_diff(onto, last, true, &mut bytes)
            }),
            Landing::Diff => timed("landing-diff", || {
                topic.landing_diff(onto, last, false, &mut bytes)
            }),
        }?;
        Ok(())
    })?;
    if let Landing::Commits(_, Some(expected)) = mode {
        if commits.last().map(|v| v.id) != Some(expected) {
            return Err(Failure::CandidateMismatch);
        }
    }
    for (id, tree) in steps {
        writeln!(out, "{id} {tree}")?;
    }
    write_commits(&mut out, commits)?;
    out.write_all(&bytes)?;
    Ok(out.flush()?)
}

pub(super) fn fsck(
    admission: &(impl Reservations + Sync),
    path: &Path,
    name: &str,
    expected: &str,
) -> Result<(), Failure> {
    let (objects, format, head) = timed("select", || selected(admission, path, name, None))?;
    let tip = checked_tip(format, name, expected, &head)?;
    let pack = objects.load_snapshot(admission, &head, td_git::pack::MAX_SNAPSHOT)?;
    tip.time_bounded()
        .verify_with(admission, &pack, crate::hash, &crate::workers::Threads)?;
    Ok(())
}

pub(super) enum Comparison {
    Series,
    SeriesPaths,
    Paths,
    Commit,
}

pub(super) fn compare(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    expected: &str,
    revision_id: &str,
    mode: Comparison,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (tip, objects, head) = revision(admission, path, name, expected)?;
    let id = Id::from_hex(tip.format(), revision_id).ok_or(Failure::Usage)?;
    let mut revisions = Vec::new();
    let mut changes = Vec::new();
    objects.inspect(admission, &head, tip, |reader| {
        match mode {
            Comparison::Series => timed("series", || reader.series(id, &mut revisions))?,
            Comparison::SeriesPaths => {
                timed("diff-series", || reader.diff_series(id, &mut changes))?
            }
            Comparison::Paths => timed("diff", || reader.diff_paths(id, &mut changes))?,
            Comparison::Commit => {
                timed("diff", || reader.diff_commit(id, &mut changes)).map_err(|e| match e {
                    td_git::pack::Error::NonLinear => Failure::MergeCommit,
                    other => other.into(),
                })?
            }
        }
        Ok(())
    })?;
    write_commits(&mut out, revisions)?;
    out.write_all(&changes)?;
    Ok(out.flush()?)
}

fn write_commits(out: &mut impl Write, revisions: Vec<td_git::pack::Revision>) -> io::Result<()> {
    for revision in revisions {
        writeln!(out, "{} commit {}", revision.id, revision.body.len())?;
        out.write_all(&revision.body)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

#[derive(PartialEq)]
pub(super) enum Cat {
    Path,
    Paths,
    Blobs,
}

pub(super) fn cat(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    expected: &str,
    files: impl Iterator<Item = OsString>,
    mode: Cat,
    mut out: impl Write,
) -> Result<(), Failure> {
    use std::os::unix::ffi::OsStrExt;
    let mut names = [const { None }; 64];
    let mut count = 0;
    for file in files {
        *names.get_mut(count).ok_or(Failure::Usage)? = Some(file);
        count += 1;
    }
    let batch = mode != Cat::Path;
    if count == 0 || !batch && count != 1 {
        return Err(Failure::Usage);
    }
    enum Request<'a> {
        Path(td_git::pack::RepoPath<'a>),
        Blob(Id),
    }
    let mut requests = [const { None }; 64];
    if mode != Cat::Blobs {
        for (slot, name) in requests.iter_mut().zip(names.iter().flatten()) {
            *slot = Some(Request::Path(
                td_git::pack::RepoPath::new(name.as_bytes()).map_err(|e| match e {
                    td_git::pack::Error::Limit => Failure::PathLimit,
                    other => other.into(),
                })?,
            ));
        }
    }
    let (tip, objects, head) = revision(admission, path, name, expected)?;
    if mode == Cat::Blobs {
        for (slot, name) in requests.iter_mut().zip(names.iter().flatten()) {
            let text = name.to_str().ok_or(Failure::Usage)?;
            *slot = Some(Request::Blob(
                Id::from_hex(tip.format(), text).ok_or(Failure::Usage)?,
            ));
        }
    }
    objects.inspect(admission, &head, tip, |reader| {
        let mut left = td_git::pack::MAX_PACK;
        timed("lookup-and-write", || {
            for item in requests.into_iter().flatten() {
                let (id, body) = match item {
                    Request::Path(path) => reader.read_path(path)?,
                    Request::Blob(id) => (id, reader.read_blob(id)?),
                };
                write_blob(&mut out, &mut left, batch, id, &body)?;
            }
            Ok(out.flush()?)
        })
    })
}

fn write_blob(
    out: &mut impl Write,
    left: &mut usize,
    batch: bool,
    id: Id,
    body: &[u8],
) -> Result<(), Failure> {
    *left = left
        .checked_sub(body.len())
        .ok_or(td_git::pack::Error::Limit)?;
    if batch {
        writeln!(out, "{id} blob {}", body.len())?;
    }
    out.write_all(body)?;
    if batch {
        out.write_all(b"\n")?;
    }
    Ok(())
}

pub(super) fn upload(
    admission: &impl Reservations,
    path: &Path,
    name: &str,
    input: impl Read,
    out: impl Write,
) -> Result<(), Failure> {
    let (objects, format, head) = selected(admission, path, name, None)?;
    objects.upload(admission, name, format, &head, input, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_absent_segment_can_skip_registration() {
        let digest = [7; 32];
        assert!(matches!(
            segment_args(None),
            Ok([Arg::Value(Bytes(_)), Arg::Value(Uint(0))])
        ));
        assert!(segment_args(Some(&(digest, 0))).is_err());
        assert!(matches!(
            segment_args(Some(&(digest, 4096))),
            Ok([Arg::Value(Bytes(id)), Arg::Value(Uint(4096))]) if id == digest
        ));
    }

    #[test]
    fn charge_blob_bytes_before_writing_a_batch_header() {
        let mut out = Vec::new();
        let id = Id::Sha1([1; 20]);
        let mut left = 3;
        for body in [b"ab".as_slice(), b"c", b""] {
            assert!(write_blob(&mut out, &mut left, true, id, body).is_ok());
        }
        assert_eq!(left, 0);
        let size = out.len();
        assert!(matches!(
            write_blob(&mut out, &mut left, true, id, b"d"),
            Err(Failure::Pack(td_git::pack::Error::Limit))
        ));
        assert_eq!(out.len(), size);
    }
}
