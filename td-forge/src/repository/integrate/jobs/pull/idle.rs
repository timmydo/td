//! The clean check of main (WARM-CHECKS.md, "The clean check") beside the
//! heartbeats of an idle slot. A job of any slot ends it.
use super::*;
use std::thread::{Scope, ScopedJoinHandle};

/// Heartbeats of a machine without a job before a clean check starts. The
/// forge sends one a second.
const IDLE: u32 = 600;
/// After one that ended without a verdict, and not for a job.
pub(super) const AGAIN: Duration = Duration::from_secs(6 * 60 * 60);

/// Ends the clean check when the slot stops waiting, for whatever reason.
pub(super) struct Stop<'a>(pub &'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct Idle<'scope, 'env, R> {
    scope: &'scope Scope<'scope, 'env>,
    stop: &'env AtomicBool,
    /// Runs a clean check if one is due.
    run: &'env R,
    beats: u32,
    running: Option<ScopedJoinHandle<'scope, Result<(), Failure>>>,
}

impl<'scope, 'env, R: Fn() -> Result<(), Failure> + Sync> Idle<'scope, 'env, R> {
    pub(super) fn new(
        scope: &'scope Scope<'scope, 'env>,
        stop: &'env AtomicBool,
        run: &'env R,
    ) -> Self {
        Self {
            scope,
            stop,
            run,
            beats: 0,
            running: None,
        }
    }

    pub(super) fn running(&self) -> bool {
        self.running.is_some()
    }

    /// One heartbeat without a job for this slot. `alone` says whether the
    /// others have none either, `after` when a failed one may be repeated.
    pub(super) fn beat(&mut self, alone: impl Fn() -> bool, after: &mut Option<Instant>) {
        let Some(running) = self.running.take() else {
            // A job of any slot begins the wait anew.
            self.beats = if alone() {
                self.beats.saturating_add(1)
            } else {
                0
            };
            if self.beats >= IDLE {
                self.beats = 0;
                if after.is_none_or(|time| Instant::now() >= time) {
                    self.stop.store(false, Ordering::Release);
                    let run = self.run;
                    self.running = std::thread::Builder::new()
                        .spawn_scoped(self.scope, run)
                        .ok();
                }
            }
            return;
        };
        if !running.is_finished() {
            if !alone() {
                self.stop.store(true, Ordering::Release);
            }
            self.running = Some(running);
            return;
        }
        let failure = match ScopedJoinHandle::join(running) {
            Ok(Ok(())) => return,
            Ok(Err(e)) => Some(e),
            Err(_) => None,
        };
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        *after = Instant::now().checked_add(AGAIN);
        failed(failure.as_ref());
    }
}

/// Says in the log that one has no verdict.
pub(super) fn failed(failure: Option<&Failure>) {
    let mut err = io::stderr().lock();
    let _ = writeln!(
        err,
        "td-forge: a clean check of main ended without a verdict"
    );
    if let Some(e) = failure {
        let _ = crate::report(e, &mut err);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// Runs until it is stopped, or fails at once.
    fn over(
        fails: bool,
        visit: impl FnOnce(&mut dyn FnMut(bool, &mut Option<Instant>) -> bool),
    ) -> u32 {
        let stop = AtomicBool::new(false);
        let runs = AtomicU32::new(0);
        let run = || {
            runs.fetch_add(1, Ordering::AcqRel);
            while !fails && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(invalid().into())
        };
        std::thread::scope(|scope| {
            let _stop = Stop(&stop);
            let mut idle = Idle::new(scope, &stop, &run);
            visit(&mut |alone, after| {
                idle.beat(|| alone, after);
                idle.running()
            });
        });
        runs.load(Ordering::Acquire)
    }

    fn wait(
        beat: &mut dyn FnMut(bool, &mut Option<Instant>) -> bool,
        alone: bool,
        after: &mut Option<Instant>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while beat(alone, after) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn it_starts_only_on_a_machine_long_idle() {
        let runs = over(false, |beat| {
            let after = &mut None;
            assert!((1..IDLE).all(|_| !beat(true, after)));
            // Another slot has a job, at whatever beat: the wait begins anew.
            assert!(!beat(false, after));
            assert!((0..IDLE / 2).all(|_| !beat(true, after)));
            assert!(!beat(false, after));
            assert!((1..IDLE).all(|_| !beat(true, after)));
            assert!(beat(true, after) && beat(true, after));
            // The slot's own job ends it: the scope returns.
        });
        assert_eq!(runs, 1);
    }

    #[test]
    fn a_job_of_another_slot_ends_it_and_it_is_tried_again() {
        let runs = over(false, |beat| {
            let after = &mut None;
            for _ in 0..2 {
                assert!((1..IDLE).all(|_| !beat(true, after)));
                assert!(beat(true, after));
                wait(beat, false, after);
                assert!(after.is_none());
            }
        });
        assert_eq!(runs, 2);
    }

    #[test]
    fn one_that_fails_waits_before_the_next() {
        let runs = over(true, |beat| {
            let after = &mut None;
            assert!((1..IDLE).all(|_| !beat(true, after)));
            assert!(beat(true, after));
            wait(beat, true, after);
            assert!(after.is_some());
            assert!((0..3 * IDLE).all(|_| !beat(true, after)));
            *after = Some(Instant::now());
            assert!((1..IDLE).all(|_| !beat(true, after)));
            assert!(beat(true, after));
        });
        assert_eq!(runs, 2);
    }
}
