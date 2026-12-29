//! Local endpoints share a short directory lock for admission and dispatch.
//! Slot locks die with their endpoints, even if the transport is interrupted.
use super::*;
use std::cell::Cell;
use std::fs::{OpenOptions, TryLockError};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, SystemTime};
use td_alloc::SmallText;
use td_db_client::wire::Ready;

const SLOTS: u64 = 16;
/// The last slot, if its connection is a small one's, which holds the lock
/// of the marker SMALL as well. It is none of the builder's capacity.
const LAST: u64 = SLOTS - 1;
const SMALL: &str = ".small";
pub(super) const FRESH: Duration = Duration::from_secs(15);
pub(super) const FRESH_MS: u64 = 15_000;

pub(super) fn eligible(retry: bool, prepared: u64, prerequisite: Option<u64>) -> u64 {
    // An explicit retry has no queue interval. An automatic claim, also
    // of a key whose attempt an override canceled, waited since preparation.
    if retry {
        return 0;
    }
    match (prepared, prerequisite) {
        (0, _) | (_, Some(0)) => 0,
        (_, Some(full)) => prepared.max(full),
        (_, None) => prepared,
    }
}

fn marker(
    root: &File,
    ordinal: u64,
    index: u64,
    suffix: &str,
    create: bool,
) -> io::Result<Option<File>> {
    let name = format_args!("builder-{ordinal}-{index}{suffix}");
    mark(root, name, create)
}

/// An empty file `name` in the repository's directory, for its lock.
pub(super) fn mark(
    root: &File,
    name: std::fmt::Arguments<'_>,
    create: bool,
) -> io::Result<Option<File>> {
    let mut buf = [0; 128];
    let path = format_args!("/proc/self/fd/{}/{name}", root.as_raw_fd());
    let p = Path::new(format_into(&mut buf, path).map_err(|_| invalid())?);
    loop {
        match p.symlink_metadata() {
            Ok(m) if m.is_file() && m.len() == 0 => {
                return Ok(Some(OpenOptions::new().read(true).write(create).open(p)?));
            }
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                let mut new = OpenOptions::new();
                new.read(true).write(true).create_new(true).mode(0o600);
                match new.open(p) {
                    // Another process made it meanwhile.
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    file => return Ok(Some(file?)),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// When a connection of builder `ordinal` last gave a sign of life, in
/// milliseconds, 0 for never. It locks nothing: an endpoint that finds its
/// mark locked, or a sweep that does, would take that for another's.
pub(super) fn seen(root: &File, ordinal: u64) -> io::Result<u64> {
    let mut last = 0;
    for index in 0..SLOTS {
        let mut buf = [0; 96];
        let root = root.as_raw_fd();
        let name = format_args!("/proc/self/fd/{root}/builder-{ordinal}-{index}");
        let path = format_into(&mut buf, name).map_err(|_| invalid())?;
        match Path::new(path).symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            meta => {
                let at = meta?.modified()?.duration_since(SystemTime::UNIX_EPOCH);
                let ms = at.map_err(|_| invalid())?.as_millis();
                last = last.max(u64::try_from(ms).map_err(|_| invalid())?);
            }
        }
    }
    Ok(last)
}

pub(super) fn acquired(result: Result<(), TryLockError>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

// A long local replay must not be mistaken for an unanswered heartbeat.
fn preparing(root: &File, ordinal: u64, index: u64) -> io::Result<bool> {
    let Some(file) = marker(root, ordinal, index, ".preparing", false)? else {
        return Ok(false);
    };
    Ok(!acquired(file.try_lock())?)
}

/// The note of a builder without room for a check, by its name.
const FULL: &str = "builder-full-";
/// A worker repeats its note twice a minute.
const FULL_FRESH: Duration = Duration::from_secs(90);

/// What a builder's last clean check of main found, by its name.
const CLEAN: &str = "builder-clean-";
/// A working machine repeats it within that time.
const CLEAN_FRESH: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// A builder that has one check to itself says so twice a minute.
const ALONE_FRESH: Duration = Duration::from_secs(90);

fn fresh(found: &ready::Finding<'_>, age: Duration) -> bool {
    age <= match found.verdict {
        ready::Verdict::Run => ALONE_FRESH,
        _ => CLEAN_FRESH,
    }
}

/// Whether builder `name` gives its full slots to a clean check now.
fn alone(root: &File, name: &str) -> bool {
    let mut buf = [0; 128];
    let file = format_args!("/proc/self/fd/{}/{CLEAN}{name}", root.as_raw_fd());
    let Ok(path) = format_into(&mut buf, file) else {
        return false;
    };
    let path = Path::new(path);
    let age = path.symlink_metadata().and_then(|meta| meta.modified());
    let limit = ready::FINDING_LIMIT as u64;
    let text = td_fs::read_bounded_real_file(path, "builder note", limit);
    let (Ok(age), Ok(text)) = (age, text) else {
        return false;
    };
    std::str::from_utf8(&text)
        .ok()
        .and_then(ready::Finding::parse)
        .filter(|found| found.verdict == ready::Verdict::Run)
        .is_some_and(|found| fresh(&found, age.elapsed().unwrap_or_default()))
}

/// Notes that builder `name` takes no checks for want of disk space.
pub(super) fn full(
    path: &Path,
    name: &str,
    suite: &[u8; 32],
    free: u16,
    needed: u16,
) -> Result<(), Failure> {
    let mut text = [0; 16];
    let text = format_into(&mut text, format_args!("{free} {needed}\n")).map_err(|_| invalid())?;
    note(path, FULL, name, suite, text)
}

/// Notes what builder `name` found in a clean check.
pub(super) fn clean(path: &Path, name: &str, suite: &[u8; 32], text: &str) -> Result<(), Failure> {
    ready::Finding::parse(text).ok_or_else(invalid)?;
    note(path, CLEAN, name, suite, text)
}

/// Keeps what an enrolled builder said, in place of the last of that kind.
pub(super) fn note(
    path: &Path,
    kind: &str,
    name: &str,
    suite: &[u8; 32],
    said: &str,
) -> Result<(), Failure> {
    mirror::check_name(name)?;
    builders::locked(path, |db, root| {
        check_suite(db, suite)?;
        let mut known = false;
        db.query("builders", &[], |r| {
            known |= text(&r, 0)? == name;
            Ok(())
        })?;
        if !known {
            return Err(refs::Error::Stale.into());
        }
        let mut file = [0; 96];
        let file = format_into(&mut file, format_args!("{kind}{name}")).map_err(|_| invalid())?;
        Ok(td_fs::replace_cache(root, file.as_ref(), said.as_bytes())?)
    })
}

/// Visits the text of each builder's note of this `kind`, and its age.
fn notes(
    path: &Path,
    kind: &str,
    limit: u64,
    mut visit: impl FnMut(&str, &str, Duration) -> Result<(), Failure>,
) -> Result<(), Failure> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|file| file.strip_prefix(kind)) else {
            continue;
        };
        let time = entry.metadata().and_then(|meta| meta.modified());
        let Some(time) = time.ok().filter(|_| mirror::check_name(name).is_ok()) else {
            continue;
        };
        if let Ok(text) = td_fs::read_bounded_real_file(&entry.path(), "builder note", limit) {
            let text = std::str::from_utf8(&text).unwrap_or_default();
            visit(name, text, time.elapsed().unwrap_or_default())?;
        }
    }
    Ok(())
}

/// Visits what each builder's last clean check found.
pub(super) fn cleaned(
    path: &Path,
    mut visit: impl FnMut(&str, ready::Finding<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let limit = ready::FINDING_LIMIT as u64;
    notes(path, CLEAN, limit, |name, text, age| {
        let found = ready::Finding::parse(text).filter(|found| fresh(found, age));
        found.map_or(Ok(()), |found| visit(name, found))
    })
}

/// A builder that takes no checks for want of disk space, in GiB.
#[derive(Clone, Copy)]
pub(super) struct Short {
    pub name: SmallText<64>,
    pub free: u16,
    pub needed: u16,
}

impl std::fmt::Display for Short {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, free, needed) = (self.name.as_str(), self.free, self.needed);
        write!(f, "{name} takes no checks: {free} GB free, {needed} needed")
    }
}

/// The builders that lately said so, by name.
pub(super) fn short_of_room(
    admission: &impl Reservations,
    path: &Path,
) -> Result<Vec<Short>, Failure> {
    let mut all = Vec::new();
    notes(path, FULL, 16, |name, text, age| {
        let sizes = text
            .strip_suffix('\n')
            .and_then(|text| text.split_once(' '))
            .and_then(|(free, needed)| Some((free.parse().ok()?, needed.parse().ok()?)));
        let Some((free, needed)) = sizes.filter(|_| age <= FULL_FRESH) else {
            return Ok(());
        };
        let name = SmallText::copy(name).ok_or_else(invalid)?;
        let short = Short { name, free, needed };
        td_alloc::push_in(admission, &mut all, short).map_err(|_| refs::Error::Allocation.into())
    })?;
    all.sort_unstable_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    Ok(all)
}

fn small(root: &File, ordinal: u64, index: u64) -> io::Result<bool> {
    if index != LAST {
        return Ok(false);
    }
    let Some(file) = marker(root, ordinal, index, SMALL, false)? else {
        return Ok(false);
    };
    Ok(!acquired(file.try_lock())?)
}

#[derive(Default)]
pub(super) struct Activity {
    pub idle: u64,
    pub busy: u64,
    first: Option<u64>,
}

impl Activity {
    fn read(root: &File, ordinal: u64) -> io::Result<Self> {
        let mut status = Self::default();
        for index in 0..SLOTS {
            let Some(file) = marker(root, ordinal, index, "", false)? else {
                continue;
            };
            if acquired(file.try_lock())? || small(root, ordinal, index)? {
                continue;
            }
            if acquired(file.try_lock_shared())? {
                status.busy += 1;
            } else if file
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age <= FRESH)
                || preparing(root, ordinal, index)?
            {
                status.idle += 1;
                status.first.get_or_insert(index);
            }
        }
        Ok(status)
    }
}

pub(super) fn visit(
    db: &mut Db<'_>,
    root: &File,
    mut visit: impl FnMut(Row<'_>, Activity) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("builders", &[], |r| {
        let activity = Activity::read(root, number(&r, 1)?)?;
        visit(r, activity)
    })
}

pub(super) fn status(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let rows = builders::locked(path, |db, root| {
        db.snapshot(|db| {
            current(db)?;
            let mut rows = Vec::new();
            visit(db, root, |r, status| {
                let name = td_alloc::string_in(admission, text(&r, 0)?)
                    .map_err(|_| refs::Error::Allocation)?;
                td_alloc::push_in(admission, &mut rows, (name, status))
                    .map_err(|_| refs::Error::Allocation)?;
                Ok(())
            })?;
            Ok(rows)
        })
    })?;
    for (name, status) in rows {
        writeln!(out, "{name} {} {}", status.idle, status.busy)?;
    }
    Ok(out.flush()?)
}

// The most running pool jobs one pass reads, as open_pool_jobs returns.
const OPEN: usize = 256;

#[derive(Clone, Copy, Default)]
struct Open {
    job: [u8; 32],
    ordinal: u64,
    slot: Option<u64>,
    turn: u64,
}

// An endpoint holding a job keeps its slot's marker under a shared lock.
fn busy(root: &File, ordinal: u64, index: u64) -> io::Result<bool> {
    let Some(file) = marker(root, ordinal, index, "", false)? else {
        return Ok(false);
    };
    if acquired(file.try_lock())? {
        return Ok(false);
    }
    acquired(file.try_lock_shared())
}

/// Visits every running pool job, and whether its endpoint still holds it.
/// Only that endpoint can record a report, so once its slot is no longer
/// busy, or busy with a later job, the job can never complete. A job
/// claimed before slots were recorded counts as held while any slot of
/// its builder is busy. Runs under the builders lock, which every claim
/// holds until its endpoint locks its slot shared.
fn running(
    db: &mut Db<'_>,
    root: &File,
    mut visit: impl FnMut(&mut Db<'_>, &Open, bool) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut open = [Open::default(); OPEN];
    let mut count = 0;
    db.query("open_pool_jobs", &[], |r| {
        let entry = open.get_mut(count).ok_or_else(invalid)?;
        *entry = Open {
            job: bytes(&r, 0)?,
            ordinal: number(&r, 1)?,
            slot: match r.get(2) {
                Some(Value::Null) => None,
                _ => Some(number(&r, 2)?),
            },
            turn: number(&r, 3)?,
        };
        count += 1;
        Ok(())
    })?;
    let open = open.get(..count).ok_or_else(invalid)?;
    for job in open {
        let held = match job.slot {
            Some(slot) => {
                busy(root, job.ordinal, slot)?
                    && !open.iter().any(|later| {
                        later.ordinal == job.ordinal
                            && later.slot == Some(slot)
                            && later.turn > job.turn
                    })
            }
            None => {
                let mut any = false;
                for index in 0..SLOTS {
                    any = any || busy(root, job.ordinal, index)?;
                }
                any
            }
        };
        visit(db, job, held)?;
    }
    Ok(())
}

/// Cancels every running pool job whose endpoint is gone, as lost, or as
/// cut off if the machine restarted since.
pub(super) fn recover(path: &Path) -> Result<(), Failure> {
    builders::locked(path, |db, root| {
        let booted = restart::booted()?;
        running(db, root, |db, job, held| match held {
            true => Ok(()),
            false => end(db, &job.job, booted || restart::cuts_off()),
        })?;
        if booted {
            restart::swept()?;
        }
        Ok(())
    })
}

/// Whether a restart now would cut off no check but those of small slots,
/// which take seconds.
pub(super) fn quiet(path: &Path) -> Result<bool, Failure> {
    builders::locked(path, |db, root| {
        let mut quiet = true;
        running(db, root, |_, job, held| {
            let small = match job.slot {
                Some(slot) => small(root, job.ordinal, slot)?,
                None => false,
            };
            quiet &= small || !held;
            Ok(())
        })?;
        Ok(quiet)
    })
}

/// Recovers lost jobs, logging a failure for the next pass to retry.
pub(super) fn sweep(path: &Path) {
    if recover(path).is_err() {
        let _ = writeln!(io::stderr().lock(), "td-forge: lost job recovery failed");
    }
}

/// Cancels a running job as lost, unless a restart of the forge's machine
/// cuts it off. A job that already ended is left.
pub(super) fn lose(db: &mut Db<'_>, job: &[u8; 32]) -> Result<(), Failure> {
    end(db, job, restart::cuts_off())
}

fn end(db: &mut Db<'_>, job: &[u8; 32], cut: bool) -> Result<(), Failure> {
    let job = Arg::Value(Bytes(job));
    let ended = match cut {
        true => apply(db, "end_exact", &[job]),
        false => {
            let now = Arg::Value(Uint(checks::timestamp_ms()));
            apply(db, "lose_job", &[job, now])
        }
    };
    match ended {
        Err(Failure::Refs(refs::Error::Stale)) => Ok(()),
        result => result,
    }
}

/// What a connection takes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Full,
    /// The operator's retry, on this builder.
    Retry,
    /// Only the checks that end in seconds.
    Light,
}

pub(super) struct Slot<'a> {
    name: &'a str,
    suite: &'a [u8; 32],
    ready: Ready,
    index: u64,
    kind: Kind,
    // Its lock says that the slot is a small one.
    _small: Option<File>,
    marker: File,
    preparing: File,
    busy: Cell<bool>,
}

fn check_suite(db: &mut Db<'_>, suite: &[u8; 32]) -> Result<(), Failure> {
    if !policy(db)?.is_some_and(|p| p.suite == *suite) {
        return Err(refs::Error::Stale.into());
    }
    Ok(())
}

impl<'a> Slot<'a> {
    pub fn open(
        path: &Path,
        name: &'a str,
        suite: &'a [u8; 32],
        kind: Kind,
    ) -> Result<Self, Failure> {
        builders::locked(path, |db, root| {
            check_suite(db, suite)?;
            let mut ordinal = None;
            db.query("builders", &[], |r| {
                if text(&r, 0)? == name {
                    ordinal = Some(number(&r, 1)?);
                }
                Ok(())
            })?;
            let ordinal = ordinal.ok_or(refs::Error::Stale)?;
            let first = if kind == Kind::Light { LAST } else { 0 };
            for index in first..SLOTS {
                let presence = marker(root, ordinal, index, "", true)?.ok_or_else(invalid)?;
                if acquired(presence.try_lock())? {
                    let preparing =
                        marker(root, ordinal, index, ".preparing", true)?.ok_or_else(invalid)?;
                    presence.set_modified(SystemTime::now())?;
                    let small = if kind == Kind::Light {
                        let file = marker(root, ordinal, index, SMALL, true)?;
                        let file = file.ok_or_else(invalid)?;
                        file.try_lock().map_err(io::Error::from)?;
                        Some(file)
                    } else {
                        None
                    };
                    return Ok(Self {
                        name,
                        suite,
                        ready: db.ready,
                        index,
                        kind,
                        _small: small,
                        marker: presence,
                        preparing,
                        busy: Cell::new(false),
                    });
                }
            }
            Err(io::Error::other("builder connection limit").into())
        })
    }

    /// The slot's presence marker: its shared lock is the busy slot.
    pub fn marker(&self) -> &File {
        &self.marker
    }

    pub fn light(&self) -> bool {
        self.kind == Kind::Light
    }

    pub fn busy(&self) -> bool {
        self.busy.get()
    }

    // The query is in name order, so ties between unused machines are stable.
    fn selection(&self, db: &mut Db<'_>, root: &File) -> Result<Option<(u64, u64)>, Failure> {
        if db.ready.store_id != self.ready.store_id
            || db.ready.store_epoch != self.ready.store_epoch
        {
            return Err(refs::Error::Stale.into());
        }
        check_suite(db, self.suite)?;
        let mut highest = 0;
        let mut best = None;
        let mut version = None;
        visit(db, root, |r, status| {
            let turn = number(&r, 5)?;
            highest = highest.max(turn);
            if self.kind != Kind::Full {
                // Only this connection may take the operator's retry, and a
                // small slot is beside the others while the builder has any.
                let capacity = number(&r, 4)?;
                let free = status.busy < capacity || (self.light() && capacity > 0);
                if text(&r, 0)? == self.name && free {
                    version = Some(number(&r, 2)?);
                }
                return Ok(());
            }
            // A clean check has it to itself, so another takes the job.
            if alone(root, text(&r, 0)?) {
                return Ok(());
            }
            let rank = (number(&r, 3)?, std::cmp::Reverse(turn));
            if status.first.is_some()
                && status.busy < number(&r, 4)?
                && best.is_none_or(|b| rank > b)
            {
                best = Some(rank);
                version = (text(&r, 0)? == self.name && status.first == Some(self.index))
                    .then_some(number(&r, 2)?);
            }
            Ok(())
        })?;
        let next = highest.checked_add(1).ok_or_else(invalid)?;
        Ok(version.map(|v| (v, next)))
    }

    pub fn selected(&self, path: &Path) -> Result<bool, Failure> {
        builders::locked(path, |db, root| {
            self.marker.set_modified(SystemTime::now())?;
            let selected = self.selection(db, root)?.is_some();
            if selected && !acquired(self.preparing.try_lock())? {
                return Err(invalid().into());
            }
            Ok(selected)
        })
    }

    pub fn waiting(&self, path: &Path) -> Result<(), Failure> {
        let root = directory(path)?;
        root.lock()?;
        self.marker.set_modified(SystemTime::now())?;
        self.preparing.unlock()?;
        Ok(())
    }

    pub fn assign(
        &self,
        admission: &impl Reservations,
        db: &mut Db<'_>,
        root: &File,
        job: &[u8; 32],
        eligible_ms: u64,
        claim: Vec<CallIn<'_>>,
    ) -> Result<bool, Failure> {
        self.marker.set_modified(SystemTime::now())?;
        let Some((version, turn)) = self.selection(db, root)? else {
            return Ok(false);
        };
        let args = [
            Arg::Value(Bytes(job)),
            Arg::Value(Text(self.name)),
            Arg::Value(Uint(version)),
            Arg::Value(Uint(turn)),
            Arg::Value(Uint(eligible_ms)),
            Arg::Value(Uint(checks::timestamp_ms())),
            Arg::Value(Uint(self.index)),
        ];
        let assign = CallIn {
            statement: db.statement("assign_builder")?,
            args: &args,
        };
        // Shortens the calls' lifetime to that of these arguments.
        let mut calls = claim;
        td_alloc::push_in(admission, &mut calls, assign).map_err(|_| refs::Error::Allocation)?;
        if !db.txn(&calls)? {
            return Err(refs::Error::Stale.into());
        }
        self.marker
            .lock_shared()
            .map_err(|_| Failure::CheckTransport(Id::Sha256(*job)))?;
        self.busy.set(true);
        Ok(true)
    }
}
