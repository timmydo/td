//! Foreground polling policy of the relay, whatever store holds the queue.
use crate::{
    admission::work::{Charge, Meter},
    ports::Deadline,
    queue_clock::ClockControl,
    smtp_receiving::Control,
};
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

pub(crate) const CAPACITY_PAUSE: Duration = Duration::from_secs(5);
pub(crate) fn log_capacity(control: &Control, stage: crate::observability::RelayStep) {
    control.log(
        crate::observability::Kind::RelayStepFailed { stage },
        None,
        None,
    );
}

pub(crate) fn meter(until: Deadline) -> Meter {
    Meter::new(
        until,
        Charge {
            io_bytes: 1024 * 1024 * 1024,
            output_bytes: 1024 * 1024 * 1024,
            records: 2 * 1024 * 1024,
            ..Default::default()
        },
    )
}

pub(crate) fn pause(control: &Control, duration: Duration) {
    let start = std::time::Instant::now();
    while !control.stop_requested() {
        let left = duration.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RepairRequest(u64);

/// The database address remains pinned for this generation. A reload or restart
/// selects a different primary, and starts a new retry clock guard of the
/// worker's minimum retry interval.
#[derive(Default)]
pub struct QueueControl {
    pub(crate) clock: Arc<ClockControl>,
    repair: AtomicU64,
}
impl QueueControl {
    pub fn request_confirmation(&self) -> bool {
        self.clock.request()
    }
    pub fn clock_status(&self) -> &'static str {
        self.clock.status()
    }
    pub fn request_repair(&self) {
        let mut current = self.repair.load(Ordering::Acquire);
        for _ in 0..32 {
            if !matches!(current & 3, 0 | 3) {
                return;
            }
            let Some(next) = (current & !3).checked_add(4).map(|next| next | 1) else {
                return;
            };
            match self.repair.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
    pub(crate) fn repair_request(&self) -> Option<RepairRequest> {
        let current = self.repair.load(Ordering::Acquire);
        (current & 3 == 1).then_some(RepairRequest(current))
    }
    pub(crate) fn finish_repair(&self, RepairRequest(request): RepairRequest, success: bool) {
        let _ = self.repair.compare_exchange(
            request,
            (request & !3) | if success { 2 } else { 3 },
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    pub fn repair_status(&self) -> &'static str {
        match self.repair.load(Ordering::Acquire) & 3 {
            1 => "requested",
            2 => "repaired",
            3 => "refused",
            _ => "idle",
        }
    }
}
/// Independent upkeep operations under one account's current relay claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetentionStep {
    Retire,
    UploadLeases,
    AbandonedOwners,
    IdleAttempts,
}

/// Between empty retention passes for one account.
pub(crate) const RETENTION_PAUSE: Duration = Duration::from_secs(600);
/// Leave a step for the next turn when little of the owner deadline remains.
pub(crate) const RETENTION_STEP_MINIMUM: Duration = Duration::from_secs(1);

pub(crate) struct RetentionCycle {
    next: RetentionStep,
    progress: bool,
}

impl RetentionCycle {
    pub(crate) fn new() -> Self {
        Self {
            next: RetentionStep::Retire,
            progress: false,
        }
    }

    pub(crate) fn next(&self) -> RetentionStep {
        self.next
    }

    /// Complete one independent step, including a definitive failure.
    /// Only the last step returns the pause before a new cycle.
    pub(crate) fn advance(&mut self, changed: bool) -> Option<Duration> {
        self.progress |= changed;
        self.next = match self.next {
            RetentionStep::Retire => RetentionStep::UploadLeases,
            RetentionStep::UploadLeases => RetentionStep::AbandonedOwners,
            RetentionStep::AbandonedOwners => RetentionStep::IdleAttempts,
            RetentionStep::IdleAttempts => RetentionStep::Retire,
        };
        if self.next == RetentionStep::Retire {
            let wait = if std::mem::take(&mut self.progress) {
                Duration::ZERO
            } else {
                RETENTION_PAUSE
            };
            return Some(wait);
        }

        None
    }
}
// Only a complete empty pass increases the wait; no lease or custody lives here.
pub(crate) struct IdlePause(Duration);
impl IdlePause {
    pub(crate) fn new() -> Self {
        Self(Duration::from_millis(250))
    }
    pub(crate) fn wake(&mut self) {
        *self = Self::new();
    }
    pub(crate) fn after_round(&mut self, active: bool, empty: bool) -> Duration {
        if active {
            self.0 = Duration::from_millis(250);
        }
        let pause = self.0;
        if !active {
            self.0 = self.0.saturating_mul(2).min(Duration::from_secs(2));
        }
        if empty {
            Duration::from_secs(30)
        } else {
            pause
        }
    }
}
// Hold the next account's place across a shared expiry rate-limit refusal.
pub(crate) struct ExpiryTurn {
    cursor: usize,
    count: NonZeroUsize,
}
impl ExpiryTurn {
    pub(crate) fn new(count: usize) -> Option<Self> {
        if count > crate::config::identities::MAX_ACCOUNTS {
            return None;
        }
        Some(Self {
            cursor: 0,
            count: NonZeroUsize::new(count)?,
        })
    }
    #[cfg(test)]
    pub(crate) fn index(&self) -> usize {
        self.cursor
    }
    pub(crate) fn current(&self, index: usize) -> bool {
        self.cursor == index
    }
    pub(crate) fn advance(&mut self) {
        self.cursor = (self.cursor + 1) % self.count;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        ports::{Tick, Time},
        queue_clock::Guard,
    };
    #[test]
    fn empty_rounds_bound_scan_rate_and_activity_restores_prompt_polling() {
        let mut idle = IdlePause::new();
        let mut elapsed = Duration::ZERO;
        let mut scans = 0;
        while elapsed < Duration::from_secs(60) {
            let pause = idle.after_round(false, false);
            assert!(pause <= Duration::from_secs(2));
            elapsed += pause;
            scans += 1;
        }
        assert!(
            scans <= 34,
            "idle queue scanned {scans} times in one minute"
        );
        // Activity in any account restores the ordinary whole-pass wait.
        for _ in 0..10 {
            assert_eq!(idle.after_round(true, false), Duration::from_millis(250));
        }
        assert_eq!(idle.after_round(false, false), Duration::from_millis(250));
        assert_eq!(idle.after_round(false, false), Duration::from_millis(500));
        assert_eq!(idle.after_round(false, false), Duration::from_secs(1));
        assert_eq!(idle.after_round(false, false), Duration::from_secs(2));
        // Only proven absence for every account admits the longer hint wait.
        assert_eq!(idle.after_round(false, true), Duration::from_secs(30));
        idle.wake();
        // A fresh arrival during a retry turn keeps fairness, but waits only
        // the reset interval before the following fresh turn.
        assert_eq!(idle.after_round(false, false), Duration::from_millis(250));
        assert_eq!(idle.after_round(false, false), Duration::from_millis(500));
        assert_eq!(idle.after_round(false, true), Duration::from_secs(30));
        assert_eq!(idle.after_round(false, false), Duration::from_secs(2));
        assert_eq!(idle.after_round(true, false), Duration::from_millis(250));
    }

    #[test]
    fn competing_expiry_backlogs_alternate_across_rate_limits() {
        let sample = |ms| Time {
            utc_ms: ms as i64,
            monotonic: Tick(ms),
        };
        let mut guard = Guard::new(sample(0)).unwrap();
        guard.confirm(sample(300_000)).unwrap();
        let mut turn = ExpiryTurn::new(2).unwrap();
        let mut admitted = Vec::new();
        for cycle in 0..24 {
            for index in 0..2 {
                if !turn.current(index) {
                    continue;
                }
                match guard.admit_expiry(sample(300_000 + cycle * 270 + index as u64 * 10)) {
                    Ok(_) => {
                        admitted.push(index);
                        turn.advance();
                    }
                    Err(error) => assert_eq!(error, crate::queue_clock::Error::RateLimited),
                }
            }
        }
        assert!(admitted.len() >= 5);
        assert!(admitted.windows(2).all(|pair| pair.first() != pair.get(1)));
        // Accounts without a lease or due work yield their place immediately.
        let previous = turn.index();
        turn.advance();
        assert_ne!(previous, turn.index());
    }
    #[test]
    fn repair_completion_cannot_finish_a_newer_request() {
        let control = QueueControl::default();
        assert_eq!(control.repair_status(), "idle");
        control.request_repair();
        let old = control.repair_request().unwrap();
        control.request_repair();
        assert_eq!(control.repair_request(), Some(old));
        control.finish_repair(old, false);
        assert_eq!(control.repair_status(), "refused");
        control.request_repair();
        let new = control.repair_request().unwrap();
        assert_ne!(old, new);
        control.finish_repair(old, true);
        assert_eq!(control.repair_status(), "requested");
        control.finish_repair(new, true);
        control.request_repair();
        assert_eq!(control.repair_request(), None);
        assert_eq!(control.repair_status(), "repaired");
    }
    #[test]
    fn retention_progress_lasts_exactly_one_cycle() {
        use RetentionStep::{AbandonedOwners, IdleAttempts, Retire, UploadLeases};
        let mut cycle = RetentionCycle::new();
        for changed in [Some(Retire), None, Some(IdleAttempts), None] {
            for step in [Retire, UploadLeases, AbandonedOwners, IdleAttempts] {
                assert_eq!(cycle.next(), step);
                let wait = cycle.advance(changed == Some(step));
                let pause = if changed.is_some() {
                    Duration::ZERO
                } else {
                    Duration::from_secs(600)
                };
                assert_eq!(wait, (step == IdleAttempts).then_some(pause));
            }
        }
    }
    #[test]
    fn relay_work_has_independent_counters_under_one_deadline() {
        use crate::admission::work::Stop;
        let cap = Deadline::after(Tick(100), 1000).unwrap();
        let mut database = meter(cap);
        let mut wire = meter(cap);
        let allowance = Charge {
            io_bytes: 1 << 30,
            output_bytes: 1 << 30,
            records: 1 << 21,
            unlinks: 0,
        };
        database.charge(Tick(100), allowance).unwrap();
        assert_eq!(database.remaining(), Charge::default());
        assert_eq!(wire.remaining(), allowance);
        assert_eq!(
            wire.charge(cap.tick(), Charge::default()),
            Err(Stop::Deadline)
        );
    }
}
