//! The machines that work for the forge, by the keys that report them:
//! DESIGN.md, "What a machine reports".
use super::*;
use machine::Report;

/// What a key that reports a machine is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository) enum Kind {
    Builder,
    Reviewer,
    Agent,
}

impl Kind {
    /// The first word of such a key's role.
    pub(in super::super) fn word(self) -> &'static str {
        match self {
            Self::Builder => "builder",
            Self::Reviewer => "reviewer",
            Self::Agent => "agent",
        }
    }

    /// The file beside the slot markers that has a key's last report, by the
    /// key's name.
    fn note(self) -> &'static str {
        match self {
            Self::Builder => "machine-builder-",
            Self::Reviewer => "machine-reviewer-",
            Self::Agent => "machine-agent-",
        }
    }
}

/// A key, what the forge knows of the program that has it, and what that
/// last said of its machine.
pub(in super::super) struct Key {
    pub(in super::super) kind: Kind,
    pub(in super::super) name: SmallText<64>,
    /// What `--machine` gave, '' for nothing.
    started: SmallText<64>,
    /// What the owner wrote beside the key, if that can name a machine and
    /// no other key of this name has another.
    label: SmallText<64>,
    labels: bool,
    /// The forge has a connection of it, or gave it work.
    live: bool,
    /// When the forge last heard of it, but for its reports.
    seen_ms: u64,
    pub(in super::super) running: u64,
    /// It takes no checks for want of disk space.
    pub(in super::super) short: Option<pool::Short>,
    /// The report, and when it came by the forge's clock.
    told: Option<(String, u64)>,
}

impl Key {
    fn new(kind: Kind, name: SmallText<64>) -> Self {
        Self {
            kind,
            name,
            started: SmallText::default(),
            label: SmallText::default(),
            labels: false,
            live: false,
            seen_ms: 0,
            running: 0,
            short: None,
            told: None,
        }
    }

    pub(in super::super) fn report(&self) -> Option<Report<'_>> {
        Report::parse(&self.told.as_ref()?.0)
    }

    fn told_ms(&self) -> u64 {
        self.told.as_ref().map_or(0, |told| told.1)
    }

    /// Whether what it last reported still counts.
    pub(in super::super) fn fresh(&self, now: u64) -> bool {
        self.told.is_some()
            && now.saturating_sub(self.told_ms()) <= machine::FRESH.as_millis() as u64
    }

    pub(in super::super) fn online(&self, now: u64) -> bool {
        self.live || self.fresh(now)
    }

    /// Whether it said of late that it gives no reviews until a person acts.
    pub(in super::super) fn needs_you(&self, now: u64) -> bool {
        let paused = |report: Report<'_>| report.paused.is_some();
        self.kind == Kind::Reviewer && self.fresh(now) && self.report().is_some_and(paused)
    }

    /// In milliseconds, 0 for never.
    pub(in super::super) fn last_ms(&self) -> u64 {
        self.seen_ms.max(self.told_ms())
    }

    /// The name to reach its machine by.
    pub(in super::super) fn machine(&self) -> Option<&str> {
        [&self.started, &self.label]
            .into_iter()
            .map(SmallText::as_str)
            .find(|name| !name.is_empty())
    }

    /// Whether its program gave that name, with `--machine`.
    pub(in super::super) fn is_started(&self) -> bool {
        !self.started.as_str().is_empty()
    }

    /// Whether both have one name without being in one row.
    pub(in super::super) fn only_named_as(&self, other: &Self) -> bool {
        self.machine().is_some() && self.machine() == other.machine() && !self.joins(other)
    }

    /// Whether both have one name, and from the same hand: `--machine` for
    /// both, or the owner's label for both.
    fn joins(&self, other: &Self) -> bool {
        self.machine().is_some()
            && self.machine() == other.machine()
            && self.started.as_str() == other.started.as_str()
    }

    fn label(&mut self, label: &str) -> Result<(), Failure> {
        if label.is_empty() {
            return Ok(());
        }
        // One that names no machine still is another label.
        let name = if machine::valid(label) { label } else { "" };
        self.label = match self.labels {
            true if name != self.label.as_str() => SmallText::default(),
            true => return Ok(()),
            false => SmallText::copy(name).ok_or_else(invalid)?,
        };
        self.labels = true;
        Ok(())
    }

    fn read(&mut self, admission: &impl Reservations, path: &Path) -> Result<(), Failure> {
        let mut buf = [0; 128];
        let file = format_args!("{}{}", self.kind.note(), self.name.as_str());
        let file = format_into(&mut buf, file).map_err(|_| invalid())?;
        let mut buf = [0; 4096];
        let file = ready::child_path(path, file, &mut buf)?;
        let time = file.symlink_metadata().and_then(|meta| meta.modified());
        let limit = machine::LIMIT as u64;
        let text = td_fs::read_bounded_real_file(file, "machine report", limit);
        // None yet, or one that another took the place of just now.
        let (Ok(time), Ok(text)) = (time, text) else {
            return Ok(());
        };
        let Some((text, report)) = std::str::from_utf8(&text)
            .ok()
            .and_then(|text| Some((text, Report::parse(text)?)))
        else {
            return Ok(());
        };
        if let Some(name) = report.name {
            self.started = SmallText::copy(name).ok_or_else(invalid)?;
        }
        let ms = time.duration_since(std::time::SystemTime::UNIX_EPOCH);
        let ms = ms.map_err(|_| invalid())?.as_millis();
        let ms = u64::try_from(ms).map_err(|_| invalid())?;
        let text = td_alloc::string_in(admission, text).map_err(state::short)?;
        self.told = Some((text, ms));
        Ok(())
    }
}

/// Keeps what builder `name` says of its machine.
pub(in super::super) fn builder(
    path: &Path,
    name: &str,
    suite: &[u8; 32],
    text: &str,
) -> Result<(), Failure> {
    Report::parse(text).ok_or_else(invalid)?;
    pool::note(path, Kind::Builder.note(), name, suite, text)
}

/// Keeps what comes over the key of reviewer or agent `name`, which can say
/// nothing for another.
pub(in crate::repository) fn take(
    admission: &impl Reservations,
    path: &Path,
    kind: Kind,
    name: &str,
    input: impl Read,
) -> Result<(), Failure> {
    check_name(name)?;
    let mut buf = [0; machine::LIMIT + 1];
    let text = crate::memory::read_text(input, &mut buf)?;
    Report::parse(text).ok_or_else(invalid)?;
    // Without the pool's lock: the file is replaced whole, and is shown only
    // while the grant is in force.
    connect(|db| {
        Objects::open(path, &db.ready.store_id, false)?;
        if kind == Kind::Agent {
            let (format, _) = current(db)?;
            ssh::authorized(db, admission, name, format)?;
        }
        Ok(())
    })?;
    let mut file = [0; 96];
    let file = format_into(&mut file, format_args!("{}{name}", kind.note()));
    let file = file.map_err(|_| invalid())?;
    Ok(td_fs::replace_cache(
        &directory(path)?,
        file.as_ref(),
        text.as_bytes(),
    )?)
}

/// Every enrolled builder and every reviewer, whether it reports or not, and
/// the agents' keys that report a machine. The files are read after the
/// store's snapshot ended.
pub(in super::super) fn load(
    admission: &impl Reservations,
    path: &Path,
) -> Result<Vec<Key>, Failure> {
    let root = directory(path)?;
    let mut all = state::read(path, |db, format| {
        let now = checks::timestamp_ms();
        let mut all = Vec::new();
        for m in state::machines(admission, db, &root)?.0 {
            let mut key = Key::new(
                Kind::Builder,
                SmallText::copy(m.name.as_str()).ok_or_else(invalid)?,
            );
            key.live = m.state(now) != "away";
            key.seen_ms = m.seen_ms;
            key.running = m.running;
            td_alloc::push_in(admission, &mut all, key).map_err(state::short)?;
        }
        for r in opinion::wanted::reviewers(admission, db)? {
            let mut key = Key::new(
                Kind::Reviewer,
                SmallText::copy(r.name.as_str()).ok_or_else(invalid)?,
            );
            key.live = r.online(now);
            key.seen_ms = r.asked_ms;
            key.running = r.reading().count() as u64;
            td_alloc::push_in(admission, &mut all, key).map_err(state::short)?;
        }
        let epoch = db.ready.store_epoch;
        db.query("agents", &[], |r| {
            // Another may not report any more.
            if ssh::granted(&r, 2, epoch, format)?.is_some() {
                let name = SmallText::copy(text(&r, 0)?).ok_or_else(invalid)?;
                let key = Key::new(Kind::Agent, name);
                td_alloc::push_in(admission, &mut all, key).map_err(state::short)?;
            }
            Ok(())
        })?;
        db.query("delegated_keys", &[], |r| {
            let Some((kind, name)) = text(&r, 1)?.split_once(' ') else {
                return Ok(());
            };
            let mut keys = all.iter_mut();
            match keys.find(|k: &&mut Key| k.kind.word() == kind && k.name.as_str() == name) {
                Some(key) => key.label(text(&r, 2)?),
                None => Ok(()),
            }
        })?;
        Ok(all)
    })?;
    let full = pool::short_of_room(admission, path)?;
    for key in &mut all {
        key.read(admission, path)?;
        if key.kind == Kind::Builder {
            let mut full = full.iter();
            key.short = full.find(|s| s.name.as_str() == key.name.as_str()).copied();
        }
    }
    all.retain(|key| key.kind != Kind::Agent || key.told.is_some());
    Ok(all)
}

/// The keys by machine: each row's first, and all of the row. Only one name
/// makes one row of two keys, both started with it or both labelled with it.
pub(in super::super) fn rows(
    keys: &[Key],
) -> impl Iterator<Item = (&Key, impl Iterator<Item = &Key>)> {
    let first = |(i, key): &(usize, &Key)| !keys.iter().take(*i).any(|k| k.joins(key));
    keys.iter().enumerate().filter(first).map(|(i, key)| {
        let more = keys.iter().skip(i + 1).filter(move |k| k.joins(key));
        (key, std::iter::once(key).chain(more))
    })
}

/// A value, or `-`.
struct Or<T>(Option<T>);

impl<T: std::fmt::Display> std::fmt::Display for Or<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("-"),
        }
    }
}

pub(in super::super) fn print(
    admission: &impl Reservations,
    path: &Path,
    mut out: impl Write,
) -> Result<(), Failure> {
    let keys = load(admission, path)?;
    let now = checks::timestamp_ms();
    writeln!(
        out,
        "# machine name named-by, then each key that reports it"
    )?;
    writeln!(out, "# key role name state last-seen running")?;
    writeln!(out, "# no-room free-gb needed-gb")?;
    writeln!(out, "# needs-you, of a reviewer that paused")?;
    writeln!(
        out,
        "# report time host account system load cores memory-free memory-mib disk-free disk-gib"
    )?;
    writeln!(out, "# build-folders mib branch")?;
    writeln!(out, "# session name state")?;
    for (first, keys) in rows(&keys) {
        let by = match first.started.as_str() {
            "" => first.machine().map(|_| "label"),
            _ => Some("--machine"),
        };
        writeln!(out, "machine {} {}", Or(first.machine()), Or(by))?;
        for key in keys {
            writeln!(
                out,
                "key {} {} {} {} {}",
                key.kind.word(),
                key.name.as_str(),
                if key.online(now) { "online" } else { "away" },
                state::At(key.last_ms()),
                key.running
            )?;
            if let Some(short) = &key.short {
                writeln!(out, "no-room {} {}", short.free, short.needed)?;
            }
            if key.needs_you(now) {
                writeln!(out, "needs-you")?;
            }
            let Some(r) = key.report() else {
                continue;
            };
            writeln!(
                out,
                "report {} {} {} {} {} {} {} {} {} {}",
                state::At(key.told_ms()),
                Or(r.host),
                Or(r.account),
                Or(r.system),
                Or(r.load.map(|l| l.0)),
                Or(r.load.map(|l| l.1)),
                Or(r.memory.map(|m| m.0)),
                Or(r.memory.map(|m| m.1)),
                Or(r.disk.map(|d| d.0)),
                Or(r.disk.map(|d| d.1)),
            )?;
            for (mib, name) in r.folders() {
                writeln!(out, "build-folders {mib} {name}")?;
            }
            match r.sessions() {
                None => writeln!(out, "# its td-mux could not be asked")?,
                Some(sessions) => {
                    for (name, state) in sessions {
                        writeln!(out, "session {name} {state}")?;
                    }
                }
            }
        }
    }
    Ok(out.flush()?)
}
