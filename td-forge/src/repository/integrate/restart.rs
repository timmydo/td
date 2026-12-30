//! A restart of this machine, which td-admin's root service orders and
//! announces (its ADMIN.md, "Restart when idle"). The forge hands out
//! no full check meanwhile and tells when none runs.
use super::*;
use std::fs::File;
use std::io::ErrorKind;

/// td-admin's state file, where this machine has one.
const STATE: &str = "TD_FORGE_RESTART";
/// The run directory, empty after each boot.
const RUN: &str = "TD_FORGE_RUN";
/// Says that no full check runs, for the waiting restart it names.
const HINT: &str = "idle";
/// Exists once the jobs that the last restart cut off have ended.
const SWEPT: &str = "swept";
/// How long the state file counts after its time, in seconds. So neither a
/// service that is gone nor a restart that never came holds checks back.
const STALE: u64 = 600;
const STATE_LIMIT: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    Restarting,
}

/// `phase` of td-admin's `job`; `at` is in seconds after the boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    phase: Phase,
    job: u64,
    at: u64,
}

fn parse(text: &str, now: u64) -> Option<State> {
    let mut words = text.strip_suffix('\n')?.split(' ');
    let phase = match words.next()? {
        "waiting" => Phase::Waiting,
        "restarting" => Phase::Restarting,
        _ => return None,
    };
    let state = State {
        phase,
        job: words.next()?.parse().ok()?,
        at: words.next()?.parse().ok()?,
    };
    (words.next().is_none() && now < state.at.checked_add(STALE)?).then_some(state)
}

fn uptime() -> Option<u64> {
    let mut buf = [0; 64];
    let read = File::open("/proc/uptime").ok()?.read(&mut buf).ok()?;
    let text = std::str::from_utf8(buf.get(..read)?).ok()?;
    text.split('.').next()?.parse().ok()
}

/// What td-admin says, and the uptime. What cannot be read says nothing:
/// the restart then comes at its limit.
fn state() -> Option<(State, u64)> {
    let path = std::env::var_os(STATE)?;
    let text = td_fs::read_bounded_real_file(path.as_ref(), "restart state", STATE_LIMIT).ok()?;
    let now = uptime()?;
    Some((parse(std::str::from_utf8(&text).ok()?, now)?, now))
}

/// Whether no full check may start: a restart waits, or comes and would cut
/// it off.
pub(super) fn held() -> bool {
    state().is_some()
}

/// An installed update that waits for the running full checks.
#[derive(Clone, Copy)]
pub(super) struct Waiting {
    job: u64,
    /// Seconds until it restarts anyway.
    left: u64,
}

pub(super) fn waiting() -> Option<Waiting> {
    let (state, now) = state()?;
    (state.phase == Phase::Waiting).then(|| Waiting {
        job: state.job,
        left: state.at.saturating_sub(now),
    })
}

impl Waiting {
    fn latest_ms(self) -> u64 {
        checks::timestamp_ms().saturating_add(self.left.saturating_mul(1000))
    }
}

impl std::fmt::Display for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Update installed, restarts after the running check, at the latest at {}",
            overrides::Utc(self.latest_ms())
        )
    }
}

/// What td-admin says of its last update, beside the state file.
const UPDATE: &str = "update";
const UPDATE_LIMIT: u64 = 128;
/// Its words for it (td-update/ADMIN.md, "Restart when idle").
const WORDS: &[&str] = &[
    "queued",
    "fetching",
    "building",
    "installing",
    "installed",
    "waiting",
    "restarting",
    "rolling-back",
    "rolled-back",
    "failed",
    "restart-failed",
    "interrupted",
    "unknown",
];

pub(super) fn commit(id: &str) -> Option<Id> {
    Id::from_hex(Format::Sha1, id).or_else(|| Id::from_hex(Format::Sha256, id))
}

/// The commit of the system that runs, as its image names it.
pub(super) struct System(Option<Id>);

impl System {
    pub(super) fn commit(self) -> Option<Id> {
        self.0
    }
}

pub(super) fn running() -> System {
    let path = Path::new("/etc/os-release");
    let text = td_fs::read_bounded_real_file(path, "system release", 4096).ok();
    let text = text.as_deref().and_then(|t| std::str::from_utf8(t).ok());
    System(text.and_then(built))
}

fn built(release: &str) -> Option<Id> {
    let mut lines = release.lines();
    let id = lines.find_map(|line| line.strip_prefix("BUILD_ID="))?;
    commit(id.trim_matches('"'))
}

impl std::fmt::Display for System {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(id) => write!(f, "{id}"),
            None => f.write_str("unknown"),
        }
    }
}

/// How far the last update of this machine is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Told {
    job: u64,
    word: &'static str,
    commit: Option<Id>,
}

/// Exactly what td-admin writes, or nothing.
fn told(text: &str) -> Option<Told> {
    let mut words = text.strip_suffix('\n')?.split(' ');
    let job = previous_number(words.next()?).ok()?;
    let word = words.next()?;
    let word = WORDS.iter().find(|w| **w == word)?;
    let commit = match words.next()? {
        "-" => None,
        id => Some(commit(id)?),
    };
    words.next().is_none().then_some(Told { job, word, commit })
}

/// One line on the last update, for `status`.
pub(super) enum Update {
    /// This machine has none, or its td-admin tells nothing.
    None,
    Unknown,
    Is {
        told: Told,
        since_ms: u64,
        /// The system that it installed runs.
        runs: bool,
        /// When a restart that waits comes at the latest.
        latest_ms: Option<u64>,
    },
}

pub(super) fn update() -> Update {
    let Some(state) = std::env::var_os(STATE) else {
        return Update::None;
    };
    match update_beside(Path::new(&state)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Update::None,
        Err(_) | Ok(None) => Update::Unknown,
        Ok(Some((told, since_ms))) => Update::Is {
            told,
            since_ms,
            runs: matches!(told.word, "installed" | "waiting" | "restarting")
                && told.commit.is_some()
                && told.commit == running().0,
            latest_ms: waiting()
                .filter(|w| w.job == told.job)
                .map(|w| w.latest_ms()),
        },
    }
}

fn update_beside(state: &Path) -> io::Result<Option<(Told, u64)>> {
    let mut buf = [0; 4096];
    let parent = state.parent().ok_or_else(invalid)?;
    let path = ready::child_path(parent, UPDATE, &mut buf)?;
    let since = path.symlink_metadata()?.modified()?;
    let text = td_fs::read_bounded_real_file(path, "update state", UPDATE_LIMIT)?;
    let since = since.duration_since(std::time::SystemTime::UNIX_EPOCH);
    let since = since.map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(0));
    Ok(std::str::from_utf8(&text)
        .ok()
        .and_then(told)
        .map(|told| (told, since)))
}

impl std::fmt::Display for Update {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Is {
            told,
            since_ms,
            runs,
            latest_ms,
        } = self
        else {
            return f.write_str(match self {
                Self::None => "none",
                _ => "unknown",
            });
        };
        f.write_str(if *runs { "runs" } else { told.word })?;
        match told.commit {
            Some(id) => write!(f, " {id}")?,
            None => f.write_str(" -")?,
        }
        write!(f, " job {} since {:#}", told.job, overrides::Utc(*since_ms))?;
        match latest_ms {
            Some(ms) => write!(f, " restarts-by {:#}", overrides::Utc(*ms)),
            None => Ok(()),
        }
    }
}

/// Whether a restart cuts jobs off now, so that one ending says nothing
/// about its check.
pub(super) fn cuts_off() -> bool {
    state().is_some_and(|(state, _)| state.phase == Phase::Restarting)
}

/// Run `f` on the name of `file` in the run directory.
pub(super) fn at<T>(file: &str, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let run = std::env::var_os(RUN).ok_or_else(invalid)?;
    f(ready::child_path(run.as_ref(), file, &mut [0; 4096])?)
}

pub(super) fn write(file: &str, bytes: &[u8]) -> io::Result<()> {
    let run = File::open(std::env::var_os(RUN).ok_or_else(invalid)?)?;
    td_fs::replace_cache(&run, file.as_ref(), bytes)
}

/// Whether no recovery of lost jobs has run since the boot, on a machine
/// that td-admin restarts. Those it finds were cut off with the machine.
pub(super) fn booted() -> io::Result<bool> {
    Ok(std::env::var_os(STATE).is_some() && !at(SWEPT, |path| path.try_exists())?)
}

pub(super) fn swept() -> io::Result<()> {
    write(SWEPT, b"")
}

/// Tell td-admin whether a waiting restart would cut off a full check or a
/// send to a mirror. A failure leaves it to the restart's limit.
pub(super) fn tell(admission: &impl Reservations, path: &Path) {
    if hint(admission, path).is_err() {
        let _ = writeln!(io::stderr().lock(), "td-forge: tell td-admin of the checks");
    }
}

fn hint(admission: &impl Reservations, path: &Path) -> Result<(), Failure> {
    // Read before the jobs are: a claim after that sees it too.
    let quiet = match waiting() {
        Some(waiting) if pool::quiet(path)? && mirror::quiet(admission, path)? => Some(waiting.job),
        _ => None,
    };
    if let Some(job) = quiet {
        let mut buf = [0; 64];
        let text = format_into(&mut buf, format_args!("idle {job}\n")).map_err(|_| invalid())?;
        return Ok(write(HINT, text.as_bytes())?);
    }
    match at(HINT, |path| std::fs::remove_file(path)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Failure::Io(e)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_counts_until_ten_minutes_after_its_time() {
        let state = |phase| State {
            phase,
            job: 7,
            at: 9000,
        };
        for (word, phase) in [
            ("waiting", Phase::Waiting),
            ("restarting", Phase::Restarting),
        ] {
            let text = format!("{word} 7 9000\n");
            for now in [0, 8999, 9000, 9599] {
                assert_eq!(parse(&text, now), Some(state(phase)), "{now}");
            }
            assert_eq!(parse(&text, 9600), None);
        }
        for text in [
            "",
            "waiting 7 9000",
            "waiting 7\n",
            "waiting 7 9000 1\n",
            "waiting  7 9000\n",
            "waiting -7 9000\n",
            "idle 7 9000\n",
            "waiting 7 9000\n\n",
            "waiting 7 18446744073709551615\n",
        ] {
            assert_eq!(parse(text, 0), None, "{text:?}");
        }
    }
}
