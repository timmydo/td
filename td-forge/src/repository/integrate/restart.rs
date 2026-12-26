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

impl std::fmt::Display for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let latest = checks::timestamp_ms().saturating_add(self.left.saturating_mul(1000));
        write!(
            f,
            "Update installed, restarts after the running check, at the latest at {}",
            overrides::Utc(latest)
        )
    }
}

/// Whether a restart cuts jobs off now, so that one ending says nothing
/// about its check.
pub(super) fn cuts_off() -> bool {
    state().is_some_and(|(state, _)| state.phase == Phase::Restarting)
}

/// Run `f` on the name of `file` in the run directory.
fn at<T>(file: &str, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let run = std::env::var_os(RUN).ok_or_else(invalid)?;
    f(ready::child_path(run.as_ref(), file, &mut [0; 4096])?)
}

fn write(file: &str, bytes: &[u8]) -> io::Result<()> {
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

/// Tell td-admin whether a waiting restart would cut off a full check. A
/// failure leaves it to the restart's limit.
pub(super) fn tell(path: &Path) {
    if hint(path).is_err() {
        let _ = writeln!(io::stderr().lock(), "td-forge: tell td-admin of the checks");
    }
}

fn hint(path: &Path) -> Result<(), Failure> {
    // Read before the jobs are: a claim after that sees it too.
    let quiet = match waiting() {
        Some(waiting) if pool::quiet(path)? => Some(waiting.job),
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
