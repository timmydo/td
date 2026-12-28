//! The time by the network, as the machine's time service last heard it
//! (td-time/DESIGN.md), and whether the machine's own clock can be used.
use std::{
    path::Path,
    time::{Duration, SystemTime},
};

/// Where the time service says what it heard.
pub const STATUS: &str = "/var/lib/td/time/status";
const BOOT: &str = "/proc/sys/kernel/random/boot_id";
const UPTIME: &str = "/proc/uptime";
/// How far another clock may be off and still agree.
const APART_MS: u64 = 5 * 60_000;
/// How long after a start to wait for the time service.
const PATIENCE: Duration = Duration::from_secs(600);

/// What the time service knows.
pub struct Heard {
    /// The time in milliseconds, if it has heard it since this machine
    /// started.
    pub time: Option<i64>,
    /// Whether the machine's clock may be written into a store. The store's
    /// own clock never goes back, so one that runs ahead must not. Where the
    /// time service hears nothing for long after a start, the clock has to
    /// do, unless the service found it too far off to correct it.
    pub usable: bool,
}

pub fn look(status: &Path) -> Heard {
    let status = match std::fs::symlink_metadata(status) {
        // The time service has said nothing yet.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        _ => text(status),
    };
    let Some(status) = status else {
        // Nobody knows what it refused.
        return Heard {
            time: None,
            usable: false,
        };
    };
    let boot = text(Path::new(BOOT)).unwrap_or_default();
    heard(&status, boot.trim_end(), uptime(), machine())
}

fn heard(status: &str, boot: &str, uptime: Option<Duration>, machine: i64) -> Heard {
    let time = uptime.and_then(|uptime| now(status, boot, uptime));
    Heard {
        time,
        // Without the name of this boot nobody knows what was refused in it.
        usable: !boot.is_empty() && !refused(status, boot) && may_use(time, machine, uptime),
    }
}

/// [`Heard::time`] of `status`.
pub fn read(status: &Path) -> Option<i64> {
    look(status).time
}

/// [`Heard::usable`] of `status`.
pub fn usable(status: &Path) -> bool {
    look(status).usable
}

/// When the time service last heard the time, before a start of the machine
/// or after it.
pub fn last(status: &Path) -> Option<i64> {
    let status = text(status)?;
    let mut lines = status.lines();
    let heard = lines.find_map(|line| line.strip_prefix("last-sync "))?;
    td_civil::parse_rfc3339(heard.split(' ').next()?)?.checked_mul(1000)
}

/// This machine's own time in milliseconds.
pub fn machine() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

/// Whether the time service left this boot's clock as it is.
fn refused(status: &str, boot: &str) -> bool {
    let mut lines = status.lines();
    lines.any(|line| line.strip_prefix("refused ") == Some(boot))
}

fn may_use(network: Option<i64>, machine: i64, uptime: Option<Duration>) -> bool {
    match network {
        Some(network) => !ahead(machine, network),
        None => uptime.is_some_and(|uptime| uptime >= PATIENCE),
    }
}

/// Whether a clock that says `at` is ahead of one that says `now`.
pub fn ahead(at: i64, now: i64) -> bool {
    at > now && !agrees(Some(now), at)
}

/// Whether the network says the same as a clock that says `at`.
pub fn agrees(network: Option<i64>, at: i64) -> bool {
    network.is_some_and(|network| network.abs_diff(at) <= APART_MS)
}

fn text(path: &Path) -> Option<String> {
    String::from_utf8(td_fs::read_bounded(path, 2048).ok()?).ok()
}

fn uptime() -> Option<Duration> {
    up(&text(Path::new(UPTIME))?)
}

fn up(uptime: &str) -> Option<Duration> {
    let seconds = uptime.split(' ').next()?;
    let (whole, hundredths) = seconds.split_once('.')?;
    let hundredths: u64 = hundredths.parse().ok().filter(|_| hundredths.len() == 2)?;
    let whole = Duration::from_secs(whole.parse().ok()?);
    whole.checked_add(Duration::from_millis(hundredths * 10))
}

fn now(status: &str, boot: &str, uptime: Duration) -> Option<i64> {
    let mut heard = status
        .lines()
        .find_map(|line| line.strip_prefix("last-sync "))?
        .split(' ');
    let (Some(at), Some(during), Some(after), None) =
        (heard.next(), heard.next(), heard.next(), heard.next())
    else {
        return None;
    };
    if during != boot {
        return None;
    }
    let since = uptime.checked_sub(Duration::from_millis(after.parse().ok()?))?;
    let since = i64::try_from(since.as_millis()).ok()?;
    td_civil::parse_rfc3339(at)?
        .checked_mul(1000)?
        .checked_add(since)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const BOOTED: &str = "0f7b1a52-0000-4000-8000-000000000001";

    #[test]
    fn the_time_goes_on_from_when_the_service_heard_it() {
        let heard = "last-sync 2026-01-01T00:00:00Z 0f7b1a52-0000-4000-8000-000000000001 5000\n\
            last-result offline\n";
        let now = |uptime| now(heard, BOOTED, up(uptime)?);
        assert_eq!(now("65.99 100.00\n"), Some(1_767_225_660_990));
        assert_eq!(now("5.00 1.00\n"), Some(1_767_225_600_000));
        for wrong in ["4.99 1.00\n", "65", "65.990 1.00\n", ""] {
            assert_eq!(now(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_service_that_heard_nothing_since_the_start_has_no_time() {
        for heard in [
            "last-sync never\nlast-result offline\n",
            "last-sync 2026-01-01T00:00:00Z 0f7b1a52-0000-4000-8000-000000000002 5000\n",
            "last-sync 2026-01-01T00:00:00Z 0f7b1a52-0000-4000-8000-000000000001\n",
            "last-sync soon 0f7b1a52-0000-4000-8000-000000000001 5000\n",
            "",
        ] {
            assert_eq!(now(heard, BOOTED, Duration::from_secs(65)), None, "{heard}");
        }
    }

    #[test]
    fn a_status_that_cannot_be_read_lets_no_clock_be_used() {
        let dir = td_fs::TempDir::new("network-time").unwrap();
        let heard = |bytes: &[u8]| {
            std::fs::write(dir.path().join("status"), bytes).unwrap();
            look(&dir.path().join("status"))
        };
        assert!(!heard(b"refused \xff").usable);
        assert!(!look(dir.path()).usable);
        // Nothing said yet is no refusal.
        let waited = uptime().is_some_and(|uptime| uptime >= PATIENCE);
        assert_eq!(look(&dir.path().join("none")).usable, waited);
        assert_eq!(heard(b"").usable, waited);
        assert_eq!(up("65.9 1.00\n"), None);
    }

    #[test]
    fn only_a_clock_close_to_the_network_agrees() {
        assert!(agrees(Some(1_000_000), 700_000));
        assert!(agrees(Some(700_000), 1_000_000));
        assert!(!agrees(Some(1_000_001), 700_000));
        assert!(!agrees(None, 700_000));
    }

    #[test]
    fn a_clock_that_runs_ahead_is_not_used() {
        let (early, late) = (Some(Duration::from_secs(5)), Some(PATIENCE));
        let network = Some(1_000_000);
        for uptime in [early, late, None] {
            assert!(may_use(network, 1_300_000, uptime));
            assert!(!may_use(network, 1_300_001, uptime));
            // The store keeps the later time by itself.
            assert!(may_use(network, 0, uptime));
        }
        assert!(!may_use(None, 1_000_000, early));
        assert!(!may_use(None, 1_000_000, None));
        assert!(may_use(None, 1_000_000, late));
    }

    /// The lines are those of td-time's own test of a refusal.
    #[test]
    fn a_clock_the_service_refused_is_not_used_however_long_the_network_is_silent() {
        let usable = |status: &str, boot| heard(status, boot, Some(PATIENCE), 1_000_000).usable;
        let status = format!("last-sync never\nlast-result offline\nrefused {BOOTED}\n");
        assert!(!usable(&status, BOOTED));
        // It is a word about this start only, and goes when the clock is set.
        assert!(usable(&status, "0f7b1a52-0000-4000-8000-000000000002"));
        assert!(usable("last-sync never\nlast-result corrected\n", BOOTED));
        assert!(usable("", BOOTED));
        assert!(!usable("", ""));
    }
}
