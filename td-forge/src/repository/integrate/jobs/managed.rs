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

#[derive(Clone, Copy, Default)]
pub(crate) enum Mode {
    #[default]
    Manual,
    Validate,
    Slot(u8),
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
    pub(super) fn started(self) -> io::Result<()> {
        if let Self::Slot(slot) = self {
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
        Ok(!matches!(self, Self::Slot(_)) || enabled()?)
    }

    pub(super) fn assigned(self, id: Id) -> io::Result<()> {
        if let Self::Slot(slot) = self {
            self.event(Event::Contact);
            let mut buf = [0; 64];
            let id = format_into(&mut buf, format_args!("{id}")).map_err(|_| invalid())?;
            td_fs::replace(marker(slot, &mut [0; 32])?, id.as_bytes(), 0o600)?;
        }
        Ok(())
    }

    pub(super) fn confirmed(self, failed: bool) -> io::Result<()> {
        if let Self::Slot(slot) = self {
            remove(marker(slot, &mut [0; 32])?)?;
            self.event(Event::Confirmed(failed));
        }
        Ok(())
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

fn work(profile: &str, mode: Mode) -> Result<(), Failure> {
    let admission = td_alloc::Alloc::UNLIMITED;
    let (suite, rest) = profile.split_once('\n').ok_or(Failure::Usage)?;
    let mut args = Vec::new();
    for word in std::iter::once("daemon").chain(rest.lines()) {
        if word.is_empty() || word.len() > 1024 || args.len() >= 42 || word.contains(['\0', '\r']) {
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

fn supervise() -> Result<(), Failure> {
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
    let (count, profile) = parse(&bytes)?;
    // An unavailable diagnostics socket must never withdraw capacity.
    let _health = health::start(count).ok();
    thread::scope(|scope| -> io::Result<()> {
        for slot in 1..=count {
            thread::Builder::new().spawn_scoped(scope, move || {
                let mode = Mode::Slot(slot);
                let result = match pending(slot) {
                    Ok(None) => guests::vacant(slot)
                        .map_err(Failure::from)
                        .and_then(|_| work(profile, mode)),
                    Ok(Some(id)) => {
                        mode.event(Event::Blocked("interrupted"));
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
                        Failure::Io(e) if e.kind() == io::ErrorKind::InvalidData => "protocol",
                        _ => "local",
                    };
                    mode.event(Event::Blocked(issue));
                    let reason = match error {
                        Failure::Io(e) => e.kind(),
                        Failure::Usage => io::ErrorKind::InvalidInput,
                        _ => io::ErrorKind::Other,
                    };
                    let _ = writeln!(
                        io::stderr().lock(),
                        "td-forge: slot {slot} stopped ({reason}), inspect assignments"
                    );
                } else {
                    mode.event(Event::Exit);
                }
            })?;
        }
        Ok(())
    })?;
    // A failed slot never re-enters the pool on the same enrollment,
    // even if the filesystem refused both marker and profile writes.
    while enabled()? {
        thread::sleep(TICK)
    }
    Ok(())
}

fn serve(home: &Path) -> Result<(), Failure> {
    std::env::set_current_dir(home)?;
    let state = Path::new(STATE);
    match td_fs::check_private_dir(state) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    std::env::set_current_dir(state)?;
    td_fs::check_private_dir(Path::new("."))?;
    // Check enrollment under the lock even if activation beat the rename.
    supervise()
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

fn activate(home: &Path) -> io::Result<()> {
    // Only the installed binary enrolling the desktop account wakes td-svc.
    if !installed_worker(
        home,
        fs::metadata(".")?.uid(),
        Path::new("/bin/td-forge"),
        Path::new("/run/td-svc-activate/socket"),
    )? || fs::metadata("/proc/self")?.uid() != 1000
        || fs::metadata("..")?.uid() != 1000
    {
        return Ok(());
    }
    let status = std::process::Command::new("/bin/td-svc")
        .args(["activate", "forge-worker"])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("worker activation refused"));
    }
    Ok(())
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

fn active(dir: &File) -> io::Result<bool> {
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
    if op == "serve" && args.next().is_none() {
        return serve(Path::new(&home));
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
            let (_, profile) = parse(data)?;
            work(profile, Mode::Validate)?;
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
            let (_, profile) = parse(data)?;
            work(profile, Mode::Validate)?;
            data
        } else {
            data
        };
        let saved = Path::new(SAVED);
        let bytes;
        let profile = if data.is_empty() {
            bytes = td_fs::read_bounded_real_file(saved, "worker configuration", MAX as u64)?;
            let (_, profile) = parse(&bytes)?;
            work(profile, Mode::Validate)?;
            bytes.as_slice()
        } else {
            data
        };
        publish_profile(
            saved,
            enabled,
            profile,
            !data.is_empty(),
            (op == "enable").then_some(|| activate(Path::new(&home))),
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
