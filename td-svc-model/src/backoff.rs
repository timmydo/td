//! Restart backoff — exponential with a cap, per DESIGN.md §6.
//!
//! No jitter. Jitter exists to spread a herd of clients across a shared
//! server; local supervision has no herd, and a dependency-free crate has no
//! RNG to draw from anyway.

use core::time::Duration;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Runs to completion. Ready when it exits 0.
    Oneshot,
    /// Runs until it stops. Ready when spawned, or when `ready=` succeeds.
    Daemon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

impl Restart {
    pub fn retries(self, kind: Kind, success: bool) -> bool {
        kind == Kind::Daemon
            && match self {
                Self::Always => true,
                Self::OnFailure => !success,
                Self::Never => false,
            }
    }
}

pub fn after_failure(previous: u32) -> u32 {
    previous.saturating_add(1)
}

/// The count after a run of `uptime`. A crash and a short clean exit both
/// count. A run as long as `CAP` forgives what came before it: restarting at
/// once after such runs is no more often than the capped hold itself.
pub fn next_count(previous: u32, uptime: Duration, success: bool) -> u32 {
    let previous = if uptime >= CAP { 0 } else { previous };
    if uptime < MIN_UPTIME || !success {
        after_failure(previous)
    } else {
        0
    }
}

/// First retry delay. PID 1's flat one second is a long time to wait for a
/// service that failed on a transient; the cap is what protects the console.
pub const BASE: Duration = Duration::from_millis(100);
/// The ceiling. A job that can never start settles here rather than scrolling
/// a serial console until the diagnostics that would explain it are gone.
pub const CAP: Duration = Duration::from_secs(300);
/// A run shorter than this counts as a fast failure. A service that stays up
/// this long and exits cleanly has its failure count reset.
pub const MIN_UPTIME: Duration = Duration::from_secs(1);

/// How long to wait before restart number `fast_failures` (1-based).
///
/// `0` is not a meaningful input — a service with no consecutive fast failures
/// is not waiting — and is treated as the first retry rather than as an
/// instant one, so a caller that is off by one still throttles.
pub fn delay(fast_failures: u32) -> Duration {
    let steps = fast_failures.saturating_sub(1).min(u32::BITS - 1);
    match BASE.checked_mul(1u32.wrapping_shl(steps)) {
        Some(d) if d < CAP => d,
        // Both the overflow arm and the past-the-cap arm land here, which is
        // the same answer: hold at the ceiling.
        _ => CAP,
    }
}

/// Is this failure worth a console line? The first one is, and so is the
/// transition into the capped hold — after that the hold is silent, because
/// the whole point of the cap is to stop filling the console.
pub fn should_report(fast_failures: u32) -> bool {
    fast_failures <= 1 || (delay(fast_failures) == CAP && delay(fast_failures - 1) != CAP)
}

use crate::ordering::Phase;

/// Explicit stops and pending cleanup are handled before ordinary exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    SpawnFailed,
    Exited {
        uptime: Duration,
        success: bool,
        reactivate: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Idle,
    Activation,
    Retry(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub phase: Phase,
    pub failures: u32,
    pub schedule: Schedule,
}

/// A failed spawn and a failed run settle dependents immediately. Only a
/// successful long-running daemon can clear the count across activations.
pub fn plan(kind: Kind, restart: Restart, previous: u32, outcome: Outcome) -> Plan {
    let failures = match outcome {
        Outcome::SpawnFailed => {
            let failures = after_failure(previous);
            if !restart.retries(kind, false) {
                return Plan {
                    phase: Phase::Failed,
                    failures,
                    schedule: Schedule::Idle,
                };
            }
            failures
        }
        Outcome::Exited {
            uptime,
            success,
            reactivate,
        } => {
            if !restart.retries(kind, success) {
                let daemon = kind == Kind::Daemon;
                let failures = if daemon && success && uptime >= MIN_UPTIME {
                    0
                } else {
                    previous
                };
                if daemon && success && reactivate {
                    return Plan {
                        phase: Phase::Down,
                        failures,
                        schedule: Schedule::Activation,
                    };
                }
                return Plan {
                    phase: if success { Phase::Ready } else { Phase::Failed },
                    failures,
                    schedule: Schedule::Idle,
                };
            }
            next_count(previous, uptime, success)
        }
    };
    let wait = delay(failures);
    Plan {
        phase: if wait >= CAP {
            Phase::Held
        } else {
            Phase::Failed
        },
        failures,
        schedule: Schedule::Retry(wait),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    Schedule,
    Recheck,
    Pending,
    Refuse,
}

/// For an admitted activation, coalesce requests until the instance exits.
/// Keep a scheduled retry intact, even in a capped hold.
pub fn activation(phase: Phase, running: bool, retry: bool) -> Activation {
    match phase {
        Phase::Ready if !running => Activation::Schedule,
        Phase::Ready | Phase::Starting => Activation::Recheck,
        Phase::Down => Activation::Pending,
        Phase::Held | Phase::Failed if retry => Activation::Pending,
        Phase::Held | Phase::Failed | Phase::Stopped | Phase::Late | Phase::WaitingForProbe => {
            Activation::Refuse
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Retired,
    Unordered,
    AfterStop,
    Running,
    Reset,
}

/// Only planned units can be picked up by the start walk. A stop outlives
/// its leader when survivors still hold the containment (I4).
pub fn explicit_start(retired: bool, ordered: bool, stopping: bool, running: bool) -> Start {
    if retired {
        Start::Retired
    } else if !ordered {
        Start::Unordered
    } else if stopping {
        Start::AfterStop
    } else if running {
        Start::Running
    } else {
        Start::Reset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_coalesces_and_preserves_existing_retries() {
        use Activation::*;
        for retry in [false, true] {
            assert_eq!(activation(Phase::Ready, false, retry), Schedule);
            assert_eq!(activation(Phase::Ready, true, retry), Recheck);
            for running in [false, true] {
                assert_eq!(activation(Phase::Starting, running, retry), Recheck);
                assert_eq!(activation(Phase::Down, running, retry), Pending);
                assert_eq!(activation(Phase::Stopped, running, retry), Refuse);
                for phase in [Phase::Failed, Phase::Held] {
                    assert_eq!(
                        activation(phase, running, retry),
                        if retry { Pending } else { Refuse }
                    );
                }
            }
        }
    }

    #[test]
    fn an_explicit_start_observes_plan_exclusion_and_waits_for_survivors() {
        for running in [false, true] {
            assert_eq!(explicit_start(true, false, true, running), Start::Retired);
            assert_eq!(
                explicit_start(false, false, true, running),
                Start::Unordered
            );
            assert_eq!(explicit_start(false, true, true, running), Start::AfterStop);
        }
        assert_eq!(explicit_start(false, true, false, true), Start::Running);
        assert_eq!(explicit_start(false, true, false, false), Start::Reset);
    }

    #[test]
    fn capped_retries_and_clean_reactivation_share_one_plan() {
        use Kind::*;
        use Outcome::*;
        use Restart::*;
        let fail = Exited {
            uptime: MIN_UPTIME,
            success: false,
            reactivate: true,
        };
        for outcome in [SpawnFailed, fail] {
            assert_eq!(
                plan(Daemon, OnFailure, u32::MAX, outcome),
                Plan {
                    phase: Phase::Held,
                    failures: u32::MAX,
                    schedule: Schedule::Retry(CAP)
                }
            );
        }
        assert_eq!(plan(Daemon, Never, 6, SpawnFailed).failures, 7);
        assert_eq!(plan(Daemon, Never, 6, fail).failures, 6);
        for brief in [true, false] {
            let exit = Exited {
                uptime: if brief { Duration::ZERO } else { MIN_UPTIME },
                success: true,
                reactivate: true,
            };
            assert_eq!(
                plan(Daemon, OnFailure, 6, exit),
                Plan {
                    phase: Phase::Down,
                    failures: if brief { 6 } else { 0 },
                    schedule: Schedule::Activation
                }
            );
            assert_eq!(
                plan(Oneshot, Always, 6, exit),
                Plan {
                    phase: Phase::Ready,
                    failures: 6,
                    schedule: Schedule::Idle
                }
            );
            let retry = plan(Daemon, Always, 6, exit);
            assert_eq!(retry.failures, if brief { 7 } else { 0 });
            assert_eq!(retry.schedule, Schedule::Retry(delay(retry.failures)));
        }
    }

    #[test]
    fn a_clean_or_a_capped_run_resets_and_only_daemons_retry() {
        assert_eq!(next_count(8, MIN_UPTIME, true), 0);
        assert_eq!(next_count(8, Duration::ZERO, true), 9);
        assert_eq!(next_count(8, MIN_UPTIME, false), 9);
        assert_eq!(next_count(u32::MAX, Duration::ZERO, false), u32::MAX);
        let almost = CAP - Duration::from_millis(1);
        assert_eq!(next_count(8, almost, false), 9);
        assert_eq!(next_count(u32::MAX, CAP, false), 1);
        assert_eq!(next_count(8, CAP, true), 0);
        for policy in [Restart::Always, Restart::OnFailure, Restart::Never] {
            for success in [true, false] {
                assert!(!policy.retries(Kind::Oneshot, success));
                assert_eq!(
                    policy.retries(Kind::Daemon, success),
                    policy == Restart::Always || (!success && policy == Restart::OnFailure)
                );
            }
        }
    }

    #[test]
    fn the_delay_doubles_from_base_until_it_reaches_the_cap() {
        assert_eq!(delay(1), Duration::from_millis(100));
        assert_eq!(delay(2), Duration::from_millis(200));
        assert_eq!(delay(3), Duration::from_millis(400));
        assert_eq!(delay(4), Duration::from_millis(800));
        assert_eq!(delay(5), Duration::from_millis(1600));
    }

    /// The cap is the property that matters: a service that can never start
    /// must not keep the supervisor busy or the console full.
    #[test]
    fn the_delay_never_exceeds_the_cap_however_many_failures() {
        for n in 0..=u32::BITS + 8 {
            assert!(delay(n) <= CAP, "delay({n}) exceeded the cap");
        }
        assert_eq!(delay(u32::MAX), CAP);
    }

    /// A large shift count is UB-adjacent in C and a panic in debug Rust; this
    /// asserts the saturating path rather than trusting the arithmetic.
    #[test]
    fn a_huge_failure_count_does_not_overflow() {
        assert_eq!(delay(1000), CAP);
        assert_eq!(delay(u32::BITS), CAP);
    }

    #[test]
    fn zero_is_treated_as_the_first_retry_not_as_no_wait() {
        assert_eq!(delay(0), BASE);
    }

    /// Reporting is the first failure and the moment it gives up, and nothing
    /// in between or after — one line when it breaks, one when it stops trying.
    #[test]
    fn reporting_covers_the_first_failure_and_the_move_into_the_hold() {
        assert!(should_report(1));
        assert!(!should_report(2));
        assert!(!should_report(3));
        let mut first_capped = 0;
        for n in 1..64 {
            if delay(n) == CAP {
                first_capped = n;
                break;
            }
        }
        assert!(first_capped > 0);
        assert!(should_report(first_capped));
        assert!(!should_report(first_capped + 1));
        assert!(!should_report(first_capped + 50));
    }
}
