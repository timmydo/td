//! Memory pressure policy. The caller supplies monotonic elapsed time.
use core::time::Duration;
const SETTLE: Duration = Duration::from_secs(15);
/// After this many actions with no calm reading between them, each settle
/// doubles, up to `SETTLE_MAX`: what it kills is not what is filling
/// memory, and killing faster would only take more.
pub const FUTILE: u32 = 3;
const SETTLE_MAX: Duration = Duration::from_secs(240);
pub const FLOOR_PERCENT: u64 = 5;
pub const PRESSURE_PERCENT: f64 = 50.0;
pub const PRESSURE_FOR: Duration = Duration::from_secs(20);
/// Pressure counts only while `MemAvailable` is under this share of RAM.
pub const SCARCE_PERCENT: u64 = 20;
/// No victim holding less than this share of `MemTotal` is killed.
const MIN_VICTIM_PERCENT: u64 = 1;

/// `/proc/meminfo`'s four lines this reads, in KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    total: u64,
    available: u64,
    swap_total: u64,
    swap_free: u64,
}

pub fn parse_meminfo(text: &str) -> Option<Memory> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|value| value.trim().parse().ok())
    };
    Some(Memory {
        total: field("MemTotal:")?,
        available: field("MemAvailable:")?,
        swap_total: field("SwapTotal:")?,
        swap_free: field("SwapFree:")?,
    })
}

fn under(part: u64, whole: u64, percent: u64) -> bool {
    part.saturating_mul(100) < whole.saturating_mul(percent)
}

/// Both under the floor; a machine with no swap counts as out of it.
fn below_floor(memory: &Memory) -> bool {
    under(memory.available, memory.total, FLOOR_PERCENT)
        && (memory.swap_total == 0 || under(memory.swap_free, memory.swap_total, FLOOR_PERCENT))
}

/// Little enough available that pressure is the machine's, not one
/// throttled cgroup's.
fn scarce(memory: &Memory) -> bool {
    under(memory.available, memory.total, SCARCE_PERCENT)
}

/// The smallest victim worth a kill, in bytes.
pub fn min_victim(memory: &Memory) -> u64 {
    memory
        .total
        .saturating_mul(1024)
        .saturating_mul(MIN_VICTIM_PERCENT)
        / 100
}

/// `full avg10` of a PSI file, in percent.
pub fn full_avg10(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix("full "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

#[derive(Debug, PartialEq)]
pub enum Reason {
    Floor,
    Pressure(f64),
}

/// What one reading says.
#[derive(Debug, PartialEq)]
pub enum Seen {
    /// Memory is no longer scarce: it has recovered.
    Calm,
    /// Scarce, but without lasting pressure: the pressure clock restarts,
    /// and nothing is forgiven.
    Scarce,
    /// Pressure while scarce, not yet for long enough.
    Building,
    Act(Reason),
}

/// Pressure has to last, timed by the clock rather than by polls, which
/// stretch under thrash; the floor acts at once.
#[derive(Default)]
pub struct Trigger {
    since: Option<Duration>,
}

impl Trigger {
    pub fn observe(&mut self, now: Duration, memory: &Memory, full: Option<f64>) -> Seen {
        if below_floor(memory) {
            self.since = None;
            return Seen::Act(Reason::Floor);
        }
        match full {
            Some(full) if full >= PRESSURE_PERCENT && scarce(memory) => {
                let since = *self.since.get_or_insert(now);
                if now.saturating_sub(since) >= PRESSURE_FOR {
                    self.since = None;
                    return Seen::Act(Reason::Pressure(full));
                }
                Seen::Building
            }
            _ => {
                self.since = None;
                if scarce(memory) {
                    Seen::Scarce
                } else {
                    Seen::Calm
                }
            }
        }
    }
}

/// Actions in a row with no calm reading between them: memory still
/// scarce after a kill, pressured or not, is not recovery.
pub fn futile_after(futile: u32, seen: &Seen) -> u32 {
    match seen {
        Seen::Calm => 0,
        Seen::Scarce | Seen::Building => futile,
        Seen::Act(_) => futile.saturating_add(1),
    }
}

/// How long to wait after the `futile`th action in a row with no calm
/// reading between.
pub fn settle(futile: u32) -> Duration {
    let doublings = futile.saturating_sub(FUTILE - 1).min(4);
    SETTLE
        .saturating_mul(1 << doublings)
        .min(SETTLE_MAX)
        .max(SETTLE)
}

/// Anonymous and shared memory from a leaf's `memory.stat`, in bytes.
/// Page cache it can drop by itself is left out; tmpfs charged to it is
/// counted, though a file another cgroup keeps open outlives the kill.
pub fn stat_held(text: &str) -> Option<u64> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    Some(field("anon")?.saturating_add(field("shmem").unwrap_or(0)))
}

/// Anonymous and shared resident memory plus swap, in bytes, and the
/// name, from `/proc/PID/status`. A kernel thread has none of them.
pub fn parse_status(text: &str) -> Option<(u64, &str)> {
    let kib = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    let name = text
        .lines()
        .find_map(|line| line.strip_prefix("Name:"))?
        .trim();
    let anon = kib("RssAnon:")?;
    let shmem = kib("RssShmem:").unwrap_or(0);
    let swapped = kib("VmSwap:").unwrap_or(0);
    Some((
        anon.saturating_add(shmem)
            .saturating_add(swapped)
            .saturating_mul(1024),
        name,
    ))
}

/// `/proc/PID/cgroup` names exactly this cgroup-v2 leaf.
pub fn in_leaf(cgroup: &str, membership: &str) -> bool {
    cgroup.lines().any(|line| line == membership)
}

pub fn populated_leaf(events: &str) -> bool {
    events.lines().any(|line| line.trim() == "populated 1")
}

/// Exclude init and values that do not identify an individual process.
pub fn candidate_pid(line: &str) -> Option<i32> {
    line.trim().parse().ok().filter(|&pid| pid > 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn membership_is_the_cgroup_v2_line_exactly() {
        let leaf = "0::/td-user-1000/session";
        assert!(in_leaf("0::/td-user-1000/session\n", leaf));
        assert!(!in_leaf("0::/system/wayland\n", leaf));
        assert!(!in_leaf("0::/td-user-1000/session/x\n", leaf));
        assert!(!in_leaf("", leaf));
    }

    #[test]
    fn status_gives_anonymous_shared_and_swapped() {
        let text = "Name:\tcargo test\nVmRSS:\t   9999 kB\nRssAnon:\t 1024 kB\n\
                    RssFile:\t 5000 kB\nRssShmem:\t 1024 kB\nVmSwap:\t  2048 kB\n";
        assert_eq!(parse_status(text), Some((4 * 1024 * 1024, "cargo test")));
        assert_eq!(
            parse_status("Name:\tsh\nRssAnon:\t4 kB\n"),
            Some((4096, "sh"))
        );
        assert_eq!(parse_status("Name:\tkthreadd\n"), None);
    }

    #[test]
    fn malformed_and_extreme_status_fields() {
        assert_eq!(parse_status("RssAnon: 1 kB"), None);
        assert_eq!(parse_status("Name: x\nRssAnon: 1 MB"), None);
        assert_eq!(
            parse_status("Name: x\nRssAnon: 1 kB\nVmSwap: junk"),
            Some((1024, "x"))
        );
        assert_eq!(
            parse_status("Name: x\nRssAnon: 18446744073709551615 kB\nVmSwap: 1 kB"),
            Some((u64::MAX, "x"))
        );
    }

    #[test]
    fn require_exact_population_and_positive_non_init_pid() {
        assert!(populated_leaf("frozen 0\n populated 1\n"));
        assert!(!populated_leaf("populated 10\npopulated 0\n"));
        for invalid in ["", "1", "0", "-7", "2 3", "2147483648"] {
            assert_eq!(candidate_pid(invalid), None);
        }
        assert_eq!(candidate_pid(" 2\n"), Some(2));
    }

    fn memory(total: u64, available: u64, swap_total: u64, swap_free: u64) -> Memory {
        Memory {
            total,
            available,
            swap_total,
            swap_free,
        }
    }

    #[test]
    fn meminfo_gives_its_four_lines() {
        let text = "MemTotal:       65012345 kB\nMemFree: 1 kB\nMemAvailable:   38000000 kB\n\
                    SwapCached: 0 kB\nSwapTotal:      16777212 kB\nSwapFree:       10000000 kB\n";
        assert_eq!(
            parse_meminfo(text),
            Some(memory(65012345, 38000000, 16777212, 10000000))
        );
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
        assert_eq!(
            parse_meminfo("MemTotal: 1 MB\nMemAvailable: 1 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n"),
            None
        );
    }

    #[test]
    fn the_floor_needs_both_memory_and_swap_low() {
        assert!(below_floor(&memory(1000, 49, 1000, 49)));
        assert!(!below_floor(&memory(1000, 50, 1000, 49)));
        assert!(!below_floor(&memory(1000, 49, 1000, 50)));
        // No swap at all: memory alone decides.
        assert!(below_floor(&memory(1000, 49, 0, 0)));
        assert!(!below_floor(&memory(1000, 500, 0, 0)));
    }

    #[test]
    fn the_smallest_victim_is_a_hundredth_of_ram() {
        // 16 GiB in KiB.
        assert_eq!(
            min_victim(&memory(16 * 1024 * 1024, 0, 0, 0)),
            16 * 1024 * 1024 * 1024 / 100
        );
    }

    #[test]
    fn full_avg10_is_read_from_the_full_line() {
        let text = "some avg10=80.00 avg60=1.00 avg300=0.00 total=1\n\
                    full avg10=52.25 avg60=0.50 avg300=0.00 total=2\n";
        assert_eq!(full_avg10(text), Some(52.25));
        assert_eq!(
            full_avg10("some avg10=80.00 avg60=1.00 avg300=0.00 total=1\n"),
            None
        );
        assert_eq!(full_avg10("full avg10=x total=2\n"), None);
    }

    #[test]
    fn pressure_must_last_while_memory_is_scarce_and_the_floor_acts_at_once() {
        let at = Duration::from_secs;
        let scarce = memory(1000, 100, 1000, 900);
        let mut trigger = Trigger::default();
        for s in 0..20 {
            assert_eq!(
                trigger.observe(at(s), &scarce, Some(PRESSURE_PERCENT)),
                Seen::Building
            );
        }
        assert_eq!(
            trigger.observe(at(20), &scarce, Some(PRESSURE_PERCENT)),
            Seen::Act(Reason::Pressure(PRESSURE_PERCENT))
        );
        // One calm reading starts the clock again.
        assert_eq!(trigger.observe(at(21), &scarce, Some(99.0)), Seen::Building);
        assert_eq!(trigger.observe(at(30), &scarce, Some(10.0)), Seen::Scarce);
        assert_eq!(trigger.observe(at(31), &scarce, Some(99.0)), Seen::Building);
        assert_eq!(trigger.observe(at(50), &scarce, Some(99.0)), Seen::Building);
        assert_eq!(
            trigger.observe(at(51), &scarce, Some(99.0)),
            Seen::Act(Reason::Pressure(99.0))
        );
        // A cgroup stalled at its own memory.high on a machine with memory
        // to spare is not thrash, however long it lasts.
        let plenty = memory(1000, 900, 1000, 900);
        for s in 100..200 {
            assert_eq!(trigger.observe(at(s), &plenty, Some(99.0)), Seen::Calm);
        }
        assert_eq!(trigger.observe(at(201), &scarce, None), Seen::Scarce);
        assert_eq!(
            trigger.observe(at(202), &memory(1000, 1, 1000, 1), None),
            Seen::Act(Reason::Floor)
        );
    }

    /// Pressure building again after a pressure kill is not recovery: the
    /// count carries across cycles, so the settle grows.
    #[test]
    fn only_a_calm_reading_forgives_futile_actions() {
        let at = Duration::from_secs;
        let scarce = memory(1000, 100, 1000, 900);
        let mut trigger = Trigger::default();
        let mut futile = 0;
        let mut now = 0;
        for _cycle in 0..FUTILE {
            loop {
                let seen = trigger.observe(at(now), &scarce, Some(99.0));
                futile = futile_after(futile, &seen);
                now += 1;
                if matches!(seen, Seen::Act(_)) {
                    break;
                }
            }
        }
        assert_eq!(futile, FUTILE);
        assert!(settle(futile) > SETTLE);
        // Pressure dipping while memory stays scarce forgives nothing.
        let dip = trigger.observe(at(now), &scarce, Some(10.0));
        assert_eq!(dip, Seen::Scarce);
        assert_eq!(futile_after(futile, &dip), FUTILE);
        let calm = trigger.observe(at(now), &memory(1000, 900, 1000, 900), None);
        assert_eq!(futile_after(futile, &calm), 0);
    }

    #[test]
    fn futile_actions_slow_down_to_a_bound() {
        assert_eq!(settle(1), SETTLE);
        assert_eq!(settle(FUTILE - 1), SETTLE);
        assert_eq!(settle(FUTILE), SETTLE * 2);
        assert_eq!(settle(FUTILE + 1), SETTLE * 4);
        assert_eq!(settle(u32::MAX), SETTLE_MAX);
    }

    #[test]
    fn a_leaf_holds_its_anonymous_and_shared_memory() {
        let stat = "anon 1000\nfile 99999\nkernel 5\nshmem 20\nfile_mapped 3\n";
        assert_eq!(stat_held(stat), Some(1020));
        assert_eq!(stat_held("anon 7\n"), Some(7));
        // `anon_thp` is not `anon`.
        assert_eq!(stat_held("anon_thp 5\nfile 1\n"), None);
    }

    #[test]
    fn repeated_or_earlier_samples_cannot_force_a_pressure_action() {
        let low = memory(1000, 150, 0, 0);
        let mut trigger = Trigger::default();
        for s in [50, 50, 49, 69] {
            assert_eq!(
                trigger.observe(Duration::from_secs(s), &low, Some(99.)),
                Seen::Building
            );
        }
        assert_eq!(
            trigger.observe(Duration::from_secs(70), &low, Some(99.)),
            Seen::Act(Reason::Pressure(99.))
        );
    }
}
