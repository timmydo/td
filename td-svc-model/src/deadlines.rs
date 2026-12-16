//! Supervisor deadlines. The host supplies monotonic timestamps.
use core::time::Duration;

/// Survivors can exit without notifying the supervisor.
pub const STOP_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
const SHUTDOWN_UNIT_SLACK: Duration = Duration::from_secs(2);

/// Allow one timeout for TERM, another for KILL, then a sweep and slack.
pub fn shutdown_wait(timeout: Duration) -> Duration {
    timeout
        .saturating_mul(2)
        .saturating_add(STOP_SWEEP_INTERVAL)
        .saturating_add(SHUTDOWN_UNIT_SLACK)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    TimeOut,
    Escalate,
}

#[derive(Clone, Copy)]
pub struct Timers<T> {
    pub timeout: Option<T>,
    pub escalate: Option<T>,
    pub sweep: Option<T>,
}

impl<T: Ord> Timers<T> {
    pub fn due(&self, now: T) -> Option<Action> {
        if self.timeout.as_ref().is_some_and(|at| *at <= now) {
            Some(Action::TimeOut)
        } else if self.escalate.as_ref().is_some_and(|at| *at <= now) {
            Some(Action::Escalate)
        } else {
            None
        }
    }

    /// Re-evaluate after any timeout or escalation has updated the unit.
    pub fn sweep_due(&self, now: T, stopping: bool, leader_present: bool) -> bool {
        stopping && !leader_present && self.sweep.as_ref().is_some_and(|at| *at <= now)
    }
}

/// A shutdown deadline remains binding when a unit keeps rescheduling sweeps.
pub fn next_wake<T: Ord>(
    start: Option<T>,
    shutdown: Option<T>,
    services: impl Iterator<Item = Timers<T>>,
) -> Option<T> {
    services
        .flat_map(|t| [t.timeout, t.escalate, t.sweep])
        .chain([start, shutdown])
        .flatten()
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shutdown_allows_both_intervals_and_saturates() {
        assert_eq!(
            shutdown_wait(Duration::from_secs(4)),
            Duration::from_secs(11)
        );
        assert_eq!(shutdown_wait(Duration::MAX), Duration::MAX);
    }
    #[test]
    fn deadlines_include_equality_and_timeout_precedes_escalation() {
        let mut t = Timers {
            timeout: Some(4),
            escalate: Some(4),
            sweep: Some(5),
        };
        assert_eq!(t.due(3), None);
        assert_eq!(t.due(4), Some(Action::TimeOut));
        t.timeout = None;
        assert_eq!(t.due(4), Some(Action::Escalate));
        assert!(!t.sweep_due(4, true, false));
        assert!(!t.sweep_due(5, false, false));
        assert!(!t.sweep_due(5, true, true));
        assert!(t.sweep_due(5, true, false));
    }
    #[test]
    fn wake_for_the_earliest_active_timer_across_units() {
        let a = Timers {
            timeout: Some(5),
            escalate: None,
            sweep: None,
        };
        let b = Timers {
            timeout: None,
            escalate: Some(4),
            sweep: Some(3),
        };
        assert_eq!(next_wake(None, None, [a, b].into_iter()), Some(3));
        assert_eq!(next_wake(Some(9), Some(2), [a, b].into_iter()), Some(2));
        assert_eq!(next_wake(Some(1), Some(2), [a, b].into_iter()), Some(1));
        assert_eq!(next_wake::<u8>(None, None, core::iter::empty()), None);
    }
}
