//! Optional per-user supervisor for the existing outbound ready protocol.
use super::*;
pub(super) mod guests;
pub(super) mod health;
mod setup;
use health::Event;
const SAVED: &str = "./configured";
use std::fs::{self, TryLockError};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::thread;
use std::time::Duration;

const STATE: &str = ".td-forge-worker";
const PROFILE: &str = "./enabled";
const MAX: usize = 48 * 1024;
const LIMIT: u8 = 16;
const TICK: Duration = Duration::from_secs(2);
/// The runner words a profile can hold: "daemon", six paths, `--kvm DIR
/// --vm-memory-mib MIB`, `--connect` and 32 transport words.
const ARGS: usize = 1 + 6 + 4 + 1 + 32;

#[derive(Clone, Copy, Default)]
pub(crate) enum Mode {
    #[default]
    Manual,
    Validate,
    Slot(u8),
    /// The small slot, which `health` leaves out.
    Light(u8),
}

fn marker(slot: u8, buf: &mut [u8; 32]) -> io::Result<&Path> {
    Ok(Path::new(
        format_into(buf, format_args!("./slot-{slot}")).map_err(|_| invalid())?,
    ))
}

fn remove(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    match File::open(".")?.sync_all() {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        result => result,
    }
}

fn enabled() -> io::Result<bool> {
    let current = fs::metadata(".")?;
    let named = match fs::symlink_metadata("../.td-forge-worker") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    Ok(named.dev() == current.dev()
        && named.ino() == current.ino()
        && named.mode() & 0o077 == 0
        && Path::new(PROFILE).try_exists()?)
}

impl Mode {
    pub(super) fn slot(self) -> Option<u8> {
        match self {
            Self::Slot(slot) | Self::Light(slot) => Some(slot),
            Self::Manual | Self::Validate => None,
        }
    }

    pub(super) fn light(self) -> bool {
        matches!(self, Self::Light(_))
    }

    pub(super) fn started(self) -> io::Result<()> {
        if let Some(slot) = self.slot() {
            self.event(Event::Offer);
            if let Err(error) = td_fs::replace(marker(slot, &mut [0; 32])?, b"unknown", 0o600) {
                // Without a durable fence, withdraw the entire enrollment.
                let _ = remove(Path::new(PROFILE));
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn enabled(self) -> io::Result<bool> {
        Ok(self.slot().is_none() || enabled()?)
    }

    pub(super) fn assigned(self, id: Id) -> io::Result<()> {
        if let Some(slot) = self.slot() {
            self.event(Event::Contact);
            let mut buf = [0; 64];
            let id = format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
            td_fs::replace(marker(slot, &mut [0; 32])?, id.as_bytes(), 0o600)?;
        }
        Ok(())
    }

    pub(super) fn confirmed(self, failed: bool) -> io::Result<()> {
        if let Some(slot) = self.slot() {
            remove(marker(slot, &mut [0; 32])?)?;
            self.event(Event::Confirmed(failed));
        }
        Ok(())
    }

    /// The forge settled the slot's job without this worker's verdict.
    pub(super) fn settled(self) -> io::Result<()> {
        if let Some(slot) = self.slot() {
            remove(marker(slot, &mut [0; 32])?)?;
            self.event(Event::Settled);
        }
        Ok(())
    }

    /// The job the slot's marker names, when it names one: an offer whose
    /// header never arrived marks `unknown`, which only the operator can
    /// reconcile.
    pub(super) fn marked(self) -> Result<Option<[u8; 32]>, Failure> {
        let Some(slot) = self.slot() else {
            return Ok(None);
        };
        match pending(slot)? {
            Some(id) if id != b"unknown" => Ok(Some(checks::digest(
                std::str::from_utf8(&id).map_err(|_| invalid())?,
            )?)),
            _ => Ok(None),
        }
    }

    /// Whether no slot of this machine has a job, by their markers.
    pub(super) fn alone(self) -> bool {
        self.slot().is_none()
            || (1..=LIMIT).all(|slot| {
                marker(slot, &mut [0; 32]).is_ok_and(|path| matches!(path.try_exists(), Ok(false)))
            })
    }

    /// Stops any guest the marked job left; the marker stays.
    pub(super) fn reclaim(self, id: Id) -> io::Result<()> {
        if let Some(slot) = self.slot() {
            let mut buf = [0; 64];
            let id = format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
            guests::reclaim(slot, id.as_bytes(), true)?;
        }
        Ok(())
    }

    /// The forge ended the marked job: stop any guest it left, then clear
    /// the marker.
    pub(super) fn reclaimed(self, id: Id) -> io::Result<()> {
        self.reclaim(id)?;
        self.settled()
    }
}

pub(in crate::repository::integrate) fn executable(path: &Path) -> io::Result<()> {
    let meta = path.metadata()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn slot_number(text: &str) -> Result<u8, Failure> {
    text.parse::<u8>()
        .ok()
        .filter(|n| (1..=LIMIT).contains(n))
        .ok_or(Failure::Usage)
}

fn parse(data: &[u8]) -> Result<(u8, &str), Failure> {
    let (count, profile) = std::str::from_utf8(data)
        .map_err(|_| invalid())?
        .split_once('\n')
        .ok_or(Failure::Usage)?;
    Ok((slot_number(count)?, profile))
}

fn configured_slots() -> Result<u8, Failure> {
    match td_fs::read_bounded_real_file(Path::new(SAVED), "worker configuration", MAX as u64) {
        Ok(data) => Ok(parse(&data)?.0),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

/// A KVM profile's parts: the slot count, suite and six paths, the kit,
/// any guest memory and the transport. Anything else is left to the
/// runner's own parse to refuse.
fn split_guest(text: &str) -> Option<(&str, &str, Option<&str>, &str)> {
    let (head, transport) = text.split_once("\n--connect\n")?;
    let (prefix, guest) = head.split_once("\n--kvm\n")?;
    let (kit, memory) = match guest.split_once("\n--vm-memory-mib\n") {
        Some((kit, mib)) => (kit, Some(mib)),
        None => (guest, None),
    };
    let line = |s: &str| !s.is_empty() && s.len() <= 1024 && !s.contains(['\n', '\r', '\0']);
    (prefix.lines().count() == 8
        && line(kit)
        && Path::new(kit).is_absolute()
        && memory.is_none_or(line))
    .then_some((prefix, kit, memory, transport))
}

/// Give a KVM profile its guest memory for its slot count, so every job
/// of one enrollment boots the same size. A profile saved before guest
/// sizing gets this host's default share.
fn sized(data: &[u8], out: &mut [u8; MAX]) -> Result<usize, Failure> {
    let (slots, _) = parse(data)?;
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    let mut tail = &mut out[..];
    if let Some((prefix, kit, memory, transport)) = split_guest(text) {
        let size = ready::guest_size(Path::new(kit), slots, memory)?;
        write!(
            tail,
            "{prefix}\n--kvm\n{kit}\n--vm-memory-mib\n{}\n--connect\n{transport}",
            size.memory_mib
        )?;
    } else {
        tail.write_all(data)?;
    }
    Ok(MAX - tail.len())
}

/// The guest a saved KVM profile boots, for the operator.
fn guest_line(out: &mut impl Write) -> Result<(), Failure> {
    let data = td_fs::read_bounded_real_file(Path::new(SAVED), "worker configuration", MAX as u64)?;
    let text = std::str::from_utf8(&data).map_err(|_| invalid())?;
    if let Some((_, kit, memory, _)) = split_guest(text) {
        let size = ready::guest_size(Path::new(kit), parse(&data)?.0, memory)?;
        writeln!(
            out,
            "each guest gets {} vCPUs and {} MiB",
            size.cpus(),
            size.memory_mib
        )?;
    }
    Ok(())
}

/// The profile of the small slot beside those of `data`: the same but for
/// the least guest. `None` where this host has no memory for one more, by
/// what the others' guests are set to, or no slot is left.
fn small(data: &[u8], out: &mut [u8; MAX]) -> Result<Option<usize>, Failure> {
    let (slots, _) = parse(data)?;
    let text = std::str::from_utf8(data).map_err(|_| invalid())?;
    let Some((prefix, kit, memory, transport)) = split_guest(text) else {
        return Ok(None);
    };
    let size = ready::guest_size(Path::new(kit), slots, memory)?;
    if slots == LIMIT || !ready::room_beside(slots, size)? {
        return Ok(None);
    }
    let mut tail = &mut out[..];
    write!(
        tail,
        "{prefix}\n--kvm\n{kit}\n--vm-memory-mib\n{}\n--connect\n{transport}",
        ready::MEMORY_FLOOR_MIB
    )?;
    Ok(Some(MAX - tail.len()))
}

fn work(data: &[u8], mode: Mode) -> Result<(), Failure> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut buf = [0; MAX];
    let n = sized(data, &mut buf)?;
    let (_, profile) = parse(buf.get(..n).ok_or_else(invalid)?)?;
    let (suite, rest) = profile.split_once('\n').ok_or(Failure::Usage)?;
    let mut args = Vec::new();
    for word in std::iter::once("daemon").chain(rest.lines()) {
        if word.is_empty() || word.len() > 1024 || args.len() >= ARGS || word.contains(['\0', '\r'])
        {
            return Err(Failure::Usage);
        }
        let arg = td_alloc::string_in(&admission, word).map_err(|_| refs::Error::Allocation)?;
        td_alloc::push_in(&admission, &mut args, OsString::from(arg))
            .map_err(|_| refs::Error::Allocation)?;
    }
    pull::worker(
        &admission,
        true,
        suite.as_ref(),
        args.into_iter(),
        io::sink(),
        mode,
    )
}

fn pending(slot: u8) -> io::Result<Option<Vec<u8>>> {
    let mut buf = [0; 32];
    let path = marker(slot, &mut buf)?;
    let id = match td_fs::read_bounded_real_file(path, "worker assignment", 64) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if id != b"unknown" && (id.len() != 64 || !id.iter().all(u8::is_ascii_hexdigit)) {
        return Err(invalid());
    }
    Ok(Some(id))
}

/// Under the enrollment lock, bind a local review to the entire marker
/// set. Two interrupted offers can both have the literal ID "unknown".
fn assignments(out: &mut impl Write, snapshot: bool) -> io::Result<Option<Id>> {
    let mut hash = None;
    for slot in 1..=LIMIT {
        let Some(id) = pending(slot)? else {
            continue;
        };
        if snapshot {
            let meta = fs::symlink_metadata(marker(slot, &mut [0; 32])?)?;
            if !meta.is_file() || meta.len() != id.len() as u64 {
                return Err(invalid());
            }
            let hash = hash.get_or_insert_with(Sha256::new);
            hash.update(&[slot, id.len() as u8]);
            hash.update(&id);
            hash.update(&meta.dev().to_be_bytes());
            hash.update(&meta.ino().to_be_bytes());
            hash.update(&meta.ctime().to_be_bytes());
            hash.update(&meta.ctime_nsec().to_be_bytes());
        }
        writeln!(
            out,
            "slot {slot} {}",
            std::str::from_utf8(&id).map_err(|_| invalid())?
        )?;
    }
    Ok(hash.map(|h| Id::Sha256(h.finalize())))
}

/// Tells the forge once a minute how this machine is, over the profile's own
/// transport, until the worker is disabled.
fn describe(name: Option<&str>, profile: &[u8]) -> Result<(), Failure> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let (_, profile) = parse(profile)?;
    let (head, connect) = profile.split_once("\n--connect\n").ok_or(Failure::Usage)?;
    // SUITE BUILDER OBJECTS SOURCES TOOLCHAIN SCRATCH, as `worker enable`.
    let mut fields = head.lines();
    let suite = checks::digest(fields.next().ok_or(Failure::Usage)?)?;
    let scratch = fields.nth(4).ok_or(Failure::Usage)?;
    let mut transport = Vec::new();
    for word in connect.lines() {
        let word = td_alloc::string_in(&admission, word).map_err(|_| refs::Error::Allocation)?;
        td_alloc::push_in(&admission, &mut transport, OsString::from(word))
            .map_err(|_| refs::Error::Allocation)?;
    }
    let over = || !enabled().unwrap_or(false);
    let tell = |text: &str| pull::tell_state(&suite, &transport, text, over, ready::hear);
    machine::keep_telling(name, Path::new(scratch), || false, tell, over);
    Ok(())
}

fn supervise(name: Option<&str>) -> Result<(), Failure> {
    let guard = directory(Path::new("."))?;
    guard.lock()?;
    if !enabled()? {
        return Ok(());
    }
    let bytes =
        match td_fs::read_bounded_real_file(Path::new(PROFILE), "worker profile", MAX as u64) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
    let (count, _) = parse(&bytes)?;
    let profile = bytes.as_slice();
    // An unavailable diagnostics socket must never withdraw capacity.
    let _health = health::start(count).ok();
    // Without it the others go on as ever.
    let mut buf = [0; MAX];
    let least = match small(profile, &mut buf) {
        Ok(Some(n)) => buf.get(..n),
        Ok(None) => {
            let _ = writeln!(
                io::stderr().lock(),
                "td-forge: no small slot beside the others: it needs a guest and {} MiB more memory",
                ready::MEMORY_FLOOR_MIB
            );
            None
        }
        Err(e) => {
            let mut err = io::stderr().lock();
            let _ = write!(err, "td-forge: no small slot beside the others: ");
            let _ = crate::report(&e, &mut err);
            None
        }
    };
    thread::scope(|scope| -> io::Result<()> {
        let others = (1..=count).map(|slot| (Mode::Slot(slot), profile));
        let least = least.map(|profile| (Mode::Light(count + 1), profile));
        for (mode, profile) in others.chain(least) {
            let slot = mode.slot().ok_or_else(invalid)?;
            thread::Builder::new().spawn_scoped(scope, move || {
                let result = match pending(slot) {
                    Ok(None) => guests::vacant(slot)
                        .map_err(Failure::from)
                        .and_then(|_| work(profile, mode)),
                    // The worker asks the forge about a named job, and
                    // clears the slot once the forge has settled it.
                    Ok(Some(id)) if id != b"unknown" => {
                        mode.event(Event::Blocked("interrupted"));
                        work(profile, mode)
                    }
                    Ok(Some(id)) => {
                        mode.event(Event::Stopped("interrupted"));
                        let _ = writeln!(
                            io::stderr().lock(),
                            "td-forge: slot {slot} waits for a person: an offer was cut off \
                             before it named its job; see `td-forge worker status`"
                        );
                        if let Err(e) = guests::reclaim(slot, &id, true) {
                            let _ = writeln!(
                                io::stderr().lock(),
                                "td-forge: slot {slot} guest cleanup failed ({})",
                                e.kind()
                            );
                        }
                        return;
                    }
                    Err(e) => Err(e.into()),
                };
                if let Err(error) = result {
                    let issue = match &error {
                        Failure::CheckTransport(_) | Failure::CheckDelivered(_, _) => "assignment",
                        Failure::CheckUnknown(_) => "interrupted",
                        Failure::Io(e) if e.kind() == io::ErrorKind::InvalidData => "protocol",
                        _ => "local",
                    };
                    mode.event(Event::Stopped(issue));
                    let reason = match error {
                        Failure::Io(e) => e.kind(),
                        Failure::Usage => io::ErrorKind::InvalidInput,
                        _ => io::ErrorKind::Other,
                    };
                    let _ = writeln!(
                        io::stderr().lock(),
                        "td-forge: slot {slot} stopped ({reason}) and waits for a person; \
                         see `td-forge worker status`"
                    );
                } else {
                    mode.event(Event::Exit);
                }
            })?;
        }
        // Without it the slots go on as ever.
        let _ = thread::Builder::new()
            .name("machine".into())
            .spawn_scoped(scope, move || describe(name, profile));
        // Without it a slot that is short of room still asks for a pass.
        let _ = thread::Builder::new()
            .name("clones".into())
            .spawn_scoped(scope, move || {
                // The td-builder follows the suite, as in `describe`.
                let builder = parse(profile).ok()?.1.lines().nth(1)?;
                ready::keep_clear(Path::new(builder), || !enabled().unwrap_or(false));
                Some(())
            });
        Ok(())
    })?;
    // A failed slot never re-enters the pool on the same enrollment,
    // even if the filesystem refused both marker and profile writes.
    while enabled()? {
        thread::sleep(TICK)
    }
    Ok(())
}

fn serve(home: &Path, name: Option<&str>) -> Result<(), Failure> {
    std::env::set_current_dir(home)?;
    let state = Path::new(STATE);
    match td_fs::check_private_dir(state) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    std::env::set_current_dir(state)?;
    td_fs::check_private_dir(Path::new("."))?;
    // Check enrollment under the lock even if activation beat the rename.
    supervise(name)
}

fn installed_worker(home: &Path, owner: u32, installed: &Path, socket: &Path) -> io::Result<bool> {
    if owner != 1000
        || !matches!(
            home.parent().and_then(Path::to_str),
            Some("/home" | "/var/home")
        )
    {
        return Ok(false);
    }
    let installed = match fs::metadata(installed) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let this = fs::metadata("/proc/self/exe")?;
    Ok(installed.dev() == this.dev() && installed.ino() == this.ino() && socket.try_exists()?)
}

/// Whether td-svc keeps `unit` for this account, whose setup is `state`.
/// Only the installed binary enrolling the desktop account wakes it.
fn supervised(home: &Path, state: &Path) -> io::Result<bool> {
    Ok(installed_worker(
        home,
        fs::metadata(state)?.uid(),
        Path::new("/bin/td-forge"),
        Path::new("/run/td-svc-activate/socket"),
    )? && fs::metadata("/proc/self")?.uid() == 1000
        && fs::metadata(home)?.uid() == 1000)
}

/// Have td-svc start `unit`, which looks for its setup in `state`: false
/// where it keeps none.
pub(in crate::repository::integrate) fn wake(
    home: &Path,
    state: &Path,
    unit: &str,
) -> io::Result<bool> {
    if !supervised(home, state)? {
        return Ok(false);
    }
    let status = svc("activate", unit)
        .stdout(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("td-svc refused to start it"));
    }
    Ok(true)
}

fn svc(op: &str, unit: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("/bin/td-svc");
    cmd.args([op, unit])
        .env_clear()
        .stdin(std::process::Stdio::null());
    cmd
}

/// What td-svc says of `unit`, where it keeps it.
pub(in crate::repository::integrate) fn say(home: &Path, state: &Path, unit: &str) {
    if supervised(home, state).unwrap_or(false) {
        let _ = svc("status", unit).status();
    }
}

fn publish_profile(
    saved: &Path,
    enabled: &Path,
    profile: &[u8],
    save: bool,
    wake: Option<impl FnOnce() -> io::Result<()>>,
) -> io::Result<()> {
    let enroll = wake.is_some();
    if let Some(wake) = wake {
        wake()?;
    }
    if save {
        td_fs::replace(saved, profile, 0o600)?;
    }
    if enroll {
        td_fs::replace(enabled, profile, 0o600)?;
    }
    Ok(())
}

pub(in crate::repository::integrate) fn active(dir: &File) -> io::Result<bool> {
    match dir.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn lock(dir: &File) -> io::Result<bool> {
    match dir.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

pub(crate) fn run(op: &str, mut args: impl Iterator<Item = OsString>) -> Result<(), Failure> {
    let home = std::env::var_os("HOME")
        .filter(|h| Path::new(h).is_absolute())
        .ok_or(Failure::Usage)?;
    if op == "serve" {
        let name = match (args.next(), args.next(), args.next()) {
            (None, ..) => None,
            (Some(word), name, None) if word == "--machine" => Some(machine::named(name)?),
            _ => return Err(Failure::Usage),
        };
        return serve(Path::new(&home), name.as_deref());
    }
    std::env::set_current_dir(&home)?;
    let state = Path::new(STATE);
    let enabled = Path::new(PROFILE);
    if matches!(op, "setup" | "setup-new" | "refresh" | "enable") {
        let mut data = [0; MAX];
        let mut tail = &mut data[..];
        for word in args {
            let s = arg(&word)?;
            if s.is_empty() || s.contains(['\n', '\r']) || s.len() > 1024 {
                return Err(Failure::Usage);
            }
            writeln!(tail, "{s}")?;
        }
        let n = MAX - tail.len();
        let data = data.get(..n).ok_or_else(invalid)?;
        let plan = matches!(op, "setup" | "setup-new")
            .then(|| setup::plan(data))
            .transpose()?;
        if plan.is_some() {
            td_fs::private_dir(state)?;
        } else if data.is_empty() || op == "refresh" {
            td_fs::check_private_dir(state)?;
        } else {
            work(data, Mode::Validate)?;
            td_fs::private_dir(state)?;
        }
        std::env::set_current_dir(state)?;
        let preparing;
        let dir = directory(Path::new("."))?;
        if !lock(&dir)? || enabled.try_exists()? {
            return Err(io::Error::other("disable and drain before enrolling").into());
        }
        // A second Settings window may have finished since the form opened.
        if op == "setup-new" {
            match fs::symlink_metadata(SAVED) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
                Ok(_) => return Err(io::Error::other("builder already configured").into()),
            }
        }
        for slot in 1..=LIMIT {
            if pending(slot)?.is_some() {
                return Err(
                    io::Error::other("inspect job-log and acknowledge interrupted work").into(),
                );
            }
        }
        let prior;
        let plan = if op == "refresh" {
            prior = td_fs::read_bounded_real_file(
                Path::new(SAVED),
                "worker configuration",
                MAX as u64,
            )?;
            Some(setup::refresh(data, &prior, Path::new(&home))?)
        } else {
            plan
        };
        let mut prepared = [0; MAX];
        let data = if let Some(plan) = plan {
            let path = Path::new("./preparing");
            td_fs::private_dir(path)?;
            preparing = directory(path)?;
            preparing.lock()?;
            let n = setup::prepare(Path::new(&home), plan, &mut prepared)?;
            let data = prepared.get(..n).ok_or_else(invalid)?;
            work(data, Mode::Validate)?;
            data
        } else {
            data
        };
        let saved = Path::new(SAVED);
        let bytes;
        let profile = if data.is_empty() {
            bytes = td_fs::read_bounded_real_file(saved, "worker configuration", MAX as u64)?;
            work(&bytes, Mode::Validate)?;
            bytes.as_slice()
        } else {
            data
        };
        // Publish the profile with its guest size settled.
        let mut sized_profile = [0; MAX];
        let n = sized(profile, &mut sized_profile)?;
        let profile = sized_profile.get(..n).ok_or_else(invalid)?;
        publish_profile(
            saved,
            enabled,
            profile,
            !data.is_empty(),
            (op == "enable")
                .then_some(|| wake(Path::new(&home), Path::new("."), "forge-worker").map(drop)),
        )?;
        return Ok(());
    }
    let request = (op, args.next(), args.next(), args.next());
    match &request {
        ("status" | "summary" | "diagnostics" | "settings" | "disable", None, None, None) => {
            match td_fs::check_private_dir(state) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if op == "status" {
                        writeln!(io::stdout().lock(), "disabled")?;
                    } else if matches!(op, "summary" | "diagnostics" | "settings") {
                        let mut out = io::stdout().lock();
                        writeln!(out, "disabled 0")?;
                        if matches!(op, "diagnostics" | "settings") {
                            health::print(&mut out, "disabled", 0, true)?;
                        }
                    }
                    return Ok(());
                }
                other => other?,
            }
        }
        ("acknowledge", Some(_), Some(_), _) if args.next().is_none() => {
            td_fs::check_private_dir(state)?
        }
        _ => return Err(Failure::Usage),
    }
    std::env::set_current_dir(state)?;
    let dir = directory(Path::new("."))?;
    match request {
        ("disable", None, None, None) => {
            match remove(enabled) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                other => other?,
            }
            Ok(())
        }
        ("status" | "summary" | "diagnostics" | "settings", None, None, None) => {
            // Keep a disabled Settings snapshot stable across the marker
            // scan and the profile fingerprint.
            let busy = active(&dir)?;
            if !busy && op != "settings" {
                dir.unlock()?;
            }
            let mut out = io::stdout().lock();
            let state = match (enabled.try_exists()?, busy) {
                (true, true) => "running",
                (true, false) => "enabled",
                (false, true)
                    if Path::new("./preparing").try_exists()?
                        && active(&directory(Path::new("./preparing"))?)? =>
                {
                    "preparing"
                }
                (false, true) => "draining",
                (false, false) => "disabled",
            };
            let mut slots = 0;
            if op != "status" {
                slots = configured_slots()?;
                writeln!(out, "{state} {slots}")?;
            } else {
                writeln!(out, "{state}")?;
                // A broken profile must not hide the assignments below.
                if guest_line(&mut out).is_err()
                    && matches!(Path::new(SAVED).try_exists(), Ok(true))
                {
                    writeln!(out, "guest size unavailable")?;
                }
            }
            let settings = op == "settings" && state == "disabled";
            let revision = assignments(&mut out, settings)?;
            if matches!(op, "diagnostics" | "settings") {
                health::print(&mut out, state, slots, true)?;
                if let Some(token) = revision {
                    writeln!(out, "reconcile {token}")?;
                } else if settings && slots > 0 {
                    let data = td_fs::read_bounded_real_file(
                        Path::new(SAVED),
                        "worker configuration",
                        MAX as u64,
                    )?;
                    if let Some(old) = setup::saved(&data) {
                        writeln!(out, "refresh {} {}", old.token, old.suite)?;
                    }
                }
            } else if op == "status" && matches!(state, "running" | "draining") {
                // The operator still needs interrupted IDs if the saved profile broke.
                match configured_slots() {
                    Ok(count) => health::print(&mut out, state, count, false)?,
                    Err(_) => writeln!(out, "worker diagnostics unavailable")?,
                }
            }
            Ok(())
        }
        ("acknowledge", Some(slot), Some(job), token) => {
            let slot = slot_number(arg(&slot)?)?;
            if !lock(&dir)?
                || enabled.try_exists()?
                || pending(slot)?.as_deref() != Some(arg(&job)?.as_bytes())
            {
                return Err(invalid().into());
            }
            if let Some(token) = token {
                let expected = Id::Sha256(checks::digest(arg(&token)?)?);
                if assignments(&mut io::sink(), true)? != Some(expected) {
                    return Err(io::Error::other("worker assignments changed").into());
                }
            }
            guests::reclaim(slot, arg(&job)?.as_bytes(), false)?;
            remove(marker(slot, &mut [0; 32])?)?;
            Ok(())
        }
        _ => Err(Failure::Usage),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn an_enrollment_stores_one_guest_size() {
        // A monitor that refuses `--limits` stands for an older kit.
        let kit = td_fs::TempDir::new("forge-kit").unwrap();
        // A child shell writes it, as kvm.rs's stand-ins say why (ETXTBSY);
        // here the refused run would read as a host without KVM.
        let written = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\nexit 1\\n' > \"$1\" && chmod 700 \"$1\"",
                "sh",
            ])
            .arg(kit.join("td-vmm"))
            .status()
            .unwrap();
        assert!(written.success());
        fs::write(kit.join("bzImage"), b"kernel").unwrap();
        for dir in ["bin", "lib", "td", "td/store"] {
            fs::create_dir(kit.join(dir)).unwrap();
        }
        let kit = kit.path().to_str().unwrap();
        let head = format!("1\n{}\n/b\n/o\n/s\n/t\n/scratch\n/r\n", "a".repeat(64));
        let mut out = [0; MAX];
        let plain = format!("{head}--connect\n/bin/ssh\n");
        let n = sized(plain.as_bytes(), &mut out).ok().unwrap();
        assert_eq!(out.get(..n).unwrap(), plain.as_bytes());
        // A malformed profile reaches the runner's parse unchanged, its
        // monitor never run.
        for bad in [
            format!("{head}--kvm\n{kit}\n--vm-memory-mib\n--connect\n/bin/ssh\n"),
            format!("{head}--kvm\n{kit}\nextra\n--connect\n/bin/ssh\n"),
            format!("{head}--kvm\nrelative\n--connect\n/bin/ssh\n"),
            format!("{head}/extra\n--kvm\n{kit}\n--connect\n/bin/ssh\n"),
        ] {
            let n = sized(bad.as_bytes(), &mut out).ok().unwrap();
            assert_eq!(out.get(..n).unwrap(), bad.as_bytes());
        }
        let explicit = format!("{head}--kvm\n{kit}\n--vm-memory-mib\n8192\n--connect\n/bin/ssh\n");
        // The largest profile still fits the runner's word limit.
        let transport = "/bin/ssh\n".repeat(32);
        let largest = explicit.replace("/bin/ssh\n", &transport);
        assert_eq!(largest.lines().count() - 2 + 1, ARGS);
        let guest = format!("{head}--kvm\n{kit}\n--connect\n/bin/ssh\n");
        let Ok(n) = sized(guest.as_bytes(), &mut out) else {
            // This host lacks KVM, mkfs.btrfs or memory for an 8 GiB guest.
            return;
        };
        let first = std::str::from_utf8(out.get(..n).unwrap())
            .unwrap()
            .to_owned();
        let (_, kit_seen, memory, transport) = split_guest(&first).unwrap();
        let mib: u32 = memory.unwrap().parse().unwrap();
        assert!((8192..=16384).contains(&mib) && mib.is_multiple_of(1024));
        assert_eq!((kit_seen, transport), (kit, "/bin/ssh\n"));
        let n = sized(first.as_bytes(), &mut out).ok().unwrap();
        assert_eq!(out.get(..n).unwrap(), first.as_bytes());
        let n = sized(explicit.as_bytes(), &mut out).ok().unwrap();
        assert_eq!(out.get(..n).unwrap(), explicit.as_bytes());
        for bad in ["8191", "16385", "8G"] {
            let profile = explicit.replace("\n8192\n", &format!("\n{bad}\n"));
            assert!(sized(profile.as_bytes(), &mut out).is_err(), "{bad}");
        }
        // One more guest of the least size, where the host has the memory.
        let mut least = [0; MAX];
        match small(explicit.as_bytes(), &mut least).ok().unwrap() {
            Some(n) => assert_eq!(least.get(..n).unwrap(), explicit.as_bytes()),
            None => {
                let size = ready::guest_size(Path::new(kit), 1, Some("8192"));
                let room = ready::room_beside(1, size.ok().unwrap());
                assert!(!room.ok().unwrap());
            }
        }
        for none in [&plain, &explicit.replacen("1\n", "16\n", 1)] {
            let made = small(none.as_bytes(), &mut least);
            assert!(!matches!(made, Ok(Some(_))));
        }
    }

    #[test]
    fn only_installed_desktop_worker_activates() {
        let dir = td_fs::TempDir::new("forge-wake").unwrap();
        let socket = dir.join("socket");
        let exe = Path::new("/proc/self/exe");
        let home = Path::new("/var/home/alice");
        assert!(!installed_worker(home, 1000, exe, &socket).unwrap());
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(installed_worker(home, 1000, exe, &socket).unwrap());
        assert!(!installed_worker(home, 1000, &socket, &socket).unwrap());
        assert!(!installed_worker(home, 0, exe, &socket).unwrap());
        assert!(!installed_worker(home, 1001, exe, &socket).unwrap());
        assert!(!installed_worker(Path::new("/var/home/alice/test"), 1000, exe, &socket).unwrap());
    }

    #[test]
    fn activation_refusal_preserves_configuration() {
        let dir = td_fs::TempDir::new("forge-enroll").unwrap();
        let saved = dir.join("configured");
        let enabled = dir.join("enabled");
        publish_profile(
            &saved,
            &enabled,
            b"first",
            true,
            None::<fn() -> io::Result<()>>,
        )
        .unwrap();
        assert!(!enabled.exists());
        assert!(publish_profile(&saved, &enabled, b"next", true, Some(|| Err(invalid()))).is_err());
        assert_eq!(fs::read(&saved).unwrap(), b"first");
        assert!(!enabled.exists());
        publish_profile(&saved, &enabled, b"next", true, Some(|| Ok(()))).unwrap();
        assert_eq!(fs::read(&enabled).unwrap(), b"next");
        assert_eq!(fs::read(&saved).unwrap(), b"next");
    }
}
