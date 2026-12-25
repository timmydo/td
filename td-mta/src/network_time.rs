//! The time by the network, as the machine's time service last heard it
//! (td-time/DESIGN.md).
use std::path::Path;

const STATUS: &str = "/var/lib/td/time/status";
const BOOT: &str = "/proc/sys/kernel/random/boot_id";
const UPTIME: &str = "/proc/uptime";
/// How far another clock may be off and still agree.
const APART_MS: u64 = 5 * 60_000;

/// The time in milliseconds, if the time service has heard it since this
/// machine started.
pub fn read() -> Option<i64> {
    let [status, boot, uptime] = [STATUS, BOOT, UPTIME].map(|path| {
        let bytes = td_fs::read_bounded(Path::new(path), 2048).ok()?;
        String::from_utf8(bytes).ok()
    });
    now(&status?, &boot?, &uptime?)
}

/// Whether the network says the same as a clock that says `at`.
pub fn agrees(network: Option<i64>, at: i64) -> bool {
    network.is_some_and(|network| network.abs_diff(at) <= APART_MS)
}

fn now(status: &str, boot: &str, uptime: &str) -> Option<i64> {
    let mut heard = status
        .lines()
        .find_map(|line| line.strip_prefix("last-sync "))?
        .split(' ');
    let (Some(at), Some(during), Some(after), None) =
        (heard.next(), heard.next(), heard.next(), heard.next())
    else {
        return None;
    };
    if during != boot.trim_end() {
        return None;
    }
    let (seconds, _) = uptime.split_once('.')?;
    let up = seconds.parse::<i64>().ok()?.checked_mul(1000)?;
    let since = up.checked_sub(after.parse().ok()?)?;
    td_civil::parse_rfc3339(at)?
        .checked_mul(1000)?
        .checked_add(since)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOTED: &str = "0f7b1a52-0000-4000-8000-000000000001\n";

    #[test]
    fn the_time_goes_on_from_when_the_service_heard_it() {
        let heard = "last-sync 2026-01-01T00:00:00Z 0f7b1a52-0000-4000-8000-000000000001 5000\n\
            last-result offline\n";
        let now = |uptime| now(heard, BOOTED, uptime);
        assert_eq!(now("65.99 100.00\n"), Some(1_767_225_660_000));
        assert_eq!(now("65"), None);
        assert_eq!(now(""), None);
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
            assert_eq!(now(heard, BOOTED, "65.00 100.00\n"), None, "{heard}");
        }
    }

    #[test]
    fn only_a_clock_close_to_the_network_agrees() {
        assert!(agrees(Some(1_000_000), 700_000));
        assert!(agrees(Some(700_000), 1_000_000));
        assert!(!agrees(Some(1_000_001), 700_000));
        assert!(!agrees(None, 700_000));
    }
}
