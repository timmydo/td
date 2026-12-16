//! One serialized compute submission and two private scanout slots.
//! The independent CPU swap chain never supplies a GPU address.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    First,
    Second,
}

/// Keep the same Frames object for the life of the session. Contexts
/// may reuse fence numbers, so match the whole job on completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Job {
    serial: u64,
    slot: Slot,
    fence: u64,
}

impl Job {
    pub fn slot(self) -> Slot {
        self.slot
    }
    pub fn fence(self) -> u64 {
        self.fence
    }
}

/// Only the most recent reset can authorize recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    serial: u64,
    pub pending: Option<Job>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Running(Job),
    Late(Job),
    Flipping(Job),
    Draining(Recovery),
    Rebuilding(Recovery),
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
    Innocent,
    Guilty,
}

/// A reset reported by the context takes priority over the fence result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    Busy,
    Signalled,
    Reset(Reset),
    Failed,
}

/// Result of a successful KMS operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flip {
    Queued,
    Presented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No work was accepted, for example a busy input before submission.
    Refused,
    Reset(Reset),
    /// Acceptance unknown. Never recycle these resources.
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Action {
    /// Stale event or a blocked submission. Existing ownership is unchanged.
    Ignore,
    /// Poll again without blocking the display thread.
    Wait,
    /// Fall back to CPU. Keep polling this job and retain its buffers.
    Late,
    /// Fall back to CPU. No work remains outstanding for this attempt.
    Cpu,
    /// A late job finished. Release its references without presenting it.
    Retired,
    /// The old front remains reserved until a queued flip is confirmed.
    Display(Flip),
    /// Keep outstanding references until reset retirement and CPU modeset.
    Recover(Recovery),
    /// Retain potentially active resources for the session.
    Disabled,
}

/// Ownership only. The caller retains the actual buffers and their mappings.
#[derive(Debug, Default)]
pub struct Frames {
    serial: u64,
    front: Option<Slot>,
    state: State,
}

impl Frames {
    /// Only a timely job can still take the next display commit.
    pub fn rendering(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    /// A cursor-only commit can restore this primary on a missed flip.
    /// Pending work carries cursor changes with its own frame instead.
    pub fn idle_front(&self) -> Option<Slot> {
        if self.state == State::Idle {
            self.front
        } else {
            None
        }
    }

    /// Prepare the selected slot and submit after checking all input fences.
    pub fn submit(
        &mut self,
        send: impl FnOnce(Slot) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        if self.state != State::Idle {
            return Err(if self.state == State::Disabled {
                Action::Disabled
            } else {
                Action::Ignore
            });
        }
        let slot = match self.front {
            Some(Slot::First) => Slot::Second,
            _ => Slot::First,
        };
        let Some(serial) = self.serial.checked_add(1) else {
            return Err(self.disable());
        };
        self.serial = serial;
        let fence = match send(slot) {
            Ok(0 | u64::MAX) => return Err(self.disable()),
            Ok(seq) => seq,
            Err(error) => return Err(self.failed(error)),
        };
        let job = Job {
            serial,
            slot,
            fence,
        };
        self.state = State::Running(job);
        Ok(job)
    }

    fn failed(&mut self, error: Failure) -> Action {
        match error {
            Failure::Refused => {
                self.state = State::Idle;
                Action::Cpu
            }
            Failure::Reset(cause) => self.reset(cause),
            Failure::Uncertain => self.disable(),
        }
    }

    /// Only a timely, signalled job in a healthy context can receive
    /// trusted drawing and a KMS commit. A missed deadline is sticky.
    pub fn poll(
        &mut self,
        job: Job,
        result: Poll,
        missed: bool,
        queue: impl FnOnce(Slot) -> Result<Flip, Failure>,
    ) -> Action {
        let late = match self.state {
            State::Running(active) if active == job => false,
            State::Late(active) if active == job => true,
            _ => return Action::Ignore,
        };
        match result {
            Poll::Failed => self.disable(),
            Poll::Reset(cause) => self.reset(cause),
            Poll::Busy if late || missed => {
                self.state = State::Late(job);
                Action::Late
            }
            Poll::Busy => Action::Wait,
            Poll::Signalled if late || missed => {
                self.state = State::Idle;
                if late {
                    Action::Retired
                } else {
                    Action::Cpu
                }
            }
            Poll::Signalled => match queue(job.slot) {
                Err(error) => self.failed(error),
                Ok(flip) => {
                    match flip {
                        Flip::Queued => self.state = State::Flipping(job),
                        Flip::Presented => {
                            self.front = Some(job.slot);
                            self.state = State::Idle;
                        }
                    }
                    Action::Display(flip)
                }
            },
        }
    }

    /// The matching flip completed or a synchronous recovery modeset
    /// installed its target. A CPU modeset instead displaces both slots.
    pub fn flipped(&mut self, job: Job) -> bool {
        if self.state != State::Flipping(job) {
            return false;
        }
        self.front = Some(job.slot);
        self.state = State::Idle;
        true
    }

    /// Only after a blocking modeset or confirmed primary flip onto independent CPU storage.
    pub fn cpu_presented(&mut self) {
        self.front = None;
        match self.state {
            State::Flipping(_) => self.state = State::Idle,
            State::Running(job) => self.state = State::Late(job),
            _ => {}
        }
    }

    /// Invalidate pending work and require a whole CPU repaint.
    pub fn reset(&mut self, cause: Reset) -> Action {
        if cause == Reset::Guilty || self.state == State::Disabled {
            return self.disable();
        }
        let Some(serial) = self.serial.checked_add(1) else {
            return self.disable();
        };
        self.serial = serial;
        let pending = match self.state {
            State::Running(job) | State::Late(job) | State::Flipping(job) => Some(job),
            State::Draining(old) => old.pending,
            _ => None,
        };
        let recovery = Recovery { serial, pending };
        self.state = State::Draining(recovery);
        Action::Recover(recovery)
    }

    /// Confirm completed reset retirement and a successful CPU modeset.
    pub fn retired_onto_cpu(&mut self, recovery: Recovery) -> bool {
        if self.state != State::Draining(recovery) {
            return false;
        }
        self.front = None;
        self.state = State::Rebuilding(recovery);
        true
    }

    /// Only after recreating the context and all resources. On an
    /// unrecoverable failure at any stage call disable instead.
    pub fn rebuilt(&mut self, recovery: Recovery) -> bool {
        if self.state != State::Rebuilding(recovery) {
            return false;
        }
        self.state = State::Idle;
        true
    }

    pub fn disable(&mut self) -> Action {
        self.state = State::Disabled;
        Action::Disabled
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    fn start(frames: &mut Frames) -> Job {
        let job = frames.submit(|_| Ok(42)).unwrap();
        assert_eq!(job.fence(), 42);
        job
    }

    fn blocked(frames: &mut Frames) {
        assert!(frames.submit(|_| panic!("reused a busy slot")).is_err());
    }

    fn no_queue(_: Slot) -> Result<Flip, Failure> {
        panic!("unexpected presentation")
    }

    fn queue(frames: &mut Frames, job: Job) {
        assert_eq!(
            frames.poll(job, Poll::Signalled, false, |slot| {
                assert_eq!(slot, job.slot());
                Ok(Flip::Queued)
            }),
            Action::Display(Flip::Queued)
        );
    }

    #[test]
    fn only_a_healthy_idle_front_can_be_restored() {
        let mut f = Frames::default();
        assert_eq!(f.idle_front(), None);
        let first = start(&mut f);
        queue(&mut f, first);
        assert!(f.flipped(first));
        assert_eq!(f.idle_front(), Some(first.slot()));
        let second = start(&mut f);
        assert!(f.rendering());
        assert_eq!(f.idle_front(), None);
        assert_eq!(f.poll(second, Poll::Busy, true, no_queue), Action::Late);
        assert!(!f.rendering());
        assert_eq!(f.idle_front(), None);
        assert_eq!(
            f.poll(second, Poll::Signalled, true, no_queue),
            Action::Retired
        );
        assert_eq!(f.idle_front(), Some(first.slot()));
        let third = start(&mut f);
        queue(&mut f, third);
        assert_eq!(f.idle_front(), None);
        assert!(f.flipped(third));
        assert_eq!(f.idle_front(), Some(third.slot()));
        assert!(matches!(f.reset(Reset::Innocent), Action::Recover(_)));
        assert_eq!(f.idle_front(), None);
        assert_eq!(f.disable(), Action::Disabled);
        assert_eq!(f.idle_front(), None);
    }

    #[test]
    fn both_flip_paths_reserve_the_front() {
        let mut f = Frames::default();
        let first = start(&mut f);
        blocked(&mut f);
        assert_eq!(f.poll(first, Poll::Busy, false, no_queue), Action::Wait);
        queue(&mut f, first);
        blocked(&mut f);
        assert!(f.flipped(first));
        let second = start(&mut f);
        assert_ne!(first.slot(), second.slot());
        assert_eq!(
            f.poll(second, Poll::Signalled, false, |_| Ok(Flip::Presented)),
            Action::Display(Flip::Presented)
        );
        let third = start(&mut f);
        assert_eq!(first.slot(), third.slot());
        assert_eq!(
            f.poll(first, Poll::Signalled, false, no_queue),
            Action::Ignore
        );
        queue(&mut f, third);
        assert!(!f.flipped(first));
        blocked(&mut f);
        f.cpu_presented();
        assert!(!f.flipped(third));
        assert_eq!(start(&mut f).slot(), Slot::First);
    }

    #[test]
    fn deadline_or_cpu_displacement_disqualifies_a_frame() {
        let mut f = Frames::default();
        let job = start(&mut f);
        assert_eq!(f.poll(job, Poll::Busy, true, no_queue), Action::Late);
        assert_eq!(f.poll(job, Poll::Busy, false, no_queue), Action::Late);
        blocked(&mut f);
        assert_eq!(
            f.poll(job, Poll::Signalled, false, no_queue),
            Action::Retired
        );
        let job = start(&mut f);
        assert_eq!(f.poll(job, Poll::Signalled, true, no_queue), Action::Cpu);
        let job = start(&mut f);
        f.cpu_presented();
        blocked(&mut f);
        assert_eq!(
            f.poll(job, Poll::Signalled, false, no_queue),
            Action::Retired
        );
    }

    #[test]
    fn definite_refusals_preserve_the_front_and_allow_retry() {
        let mut f = Frames::default();
        let job = start(&mut f);
        queue(&mut f, job);
        assert!(f.flipped(job));
        assert_eq!(f.submit(|_| Err(Failure::Refused)), Err(Action::Cpu));
        let job = start(&mut f);
        assert_eq!(
            f.poll(job, Poll::Signalled, false, |_| Err(Failure::Refused)),
            Action::Cpu
        );
        assert_eq!(start(&mut f).slot(), Slot::Second);
    }

    fn recovery(action: Action) -> Recovery {
        let Action::Recover(r) = action else {
            panic!("expected recovery")
        };
        r
    }

    #[test]
    fn reset_requires_retirement_displacement_and_recreation_in_order() {
        let mut f = Frames::default();
        let job = start(&mut f);
        let stale = recovery(f.poll(job, Poll::Reset(Reset::Innocent), false, no_queue));
        let current = recovery(f.reset(Reset::Innocent));
        assert_eq!(current.pending, Some(job));
        assert!(!f.retired_onto_cpu(stale));
        assert!(!f.rebuilt(current));
        blocked(&mut f);
        assert!(f.retired_onto_cpu(current));
        blocked(&mut f);
        assert!(!f.rebuilt(stale));
        assert!(f.rebuilt(current));
        let next = start(&mut f);
        assert_eq!(
            f.poll(job, Poll::Signalled, false, no_queue),
            Action::Ignore
        );
        queue(&mut f, next);
        let r = recovery(f.reset(Reset::Innocent));
        assert_eq!(r.pending, Some(next));
        assert!(!f.flipped(next));
        assert!(f.retired_onto_cpu(r));
        assert_eq!(f.disable(), Action::Disabled);
        assert!(!f.rebuilt(r));
        blocked(&mut f);
    }

    #[test]
    fn reset_during_submission_or_flip_enters_recovery() {
        let mut f = Frames::default();
        let r = recovery(
            f.submit(|_| Err(Failure::Reset(Reset::Innocent)))
                .unwrap_err(),
        );
        assert_eq!(r.pending, None);
        assert!(f.retired_onto_cpu(r));
        assert!(f.rebuilt(r));
        let job = start(&mut f);
        let r = recovery(f.poll(job, Poll::Signalled, false, |_| {
            Err(Failure::Reset(Reset::Innocent))
        }));
        assert_eq!(r.pending, Some(job));
        blocked(&mut f);
    }

    #[test]
    fn ambiguous_work_and_guilty_resets_are_terminal() {
        for result in [
            Ok(0),
            Ok(u64::MAX),
            Err(Failure::Uncertain),
            Err(Failure::Reset(Reset::Guilty)),
        ] {
            let mut f = Frames::default();
            assert_eq!(f.submit(|_| result), Err(Action::Disabled));
            f.cpu_presented();
            assert_eq!(f.reset(Reset::Innocent), Action::Disabled);
            blocked(&mut f);
        }
        for result in [Poll::Failed, Poll::Reset(Reset::Guilty), Poll::Signalled] {
            let mut f = Frames::default();
            let job = start(&mut f);
            assert_eq!(
                f.poll(job, result, false, |_| Err(Failure::Uncertain)),
                Action::Disabled
            );
            blocked(&mut f);
        }
        let mut f = Frames {
            serial: u64::MAX,
            ..Frames::default()
        };
        assert_eq!(f.submit(|_| panic!()), Err(Action::Disabled));
    }
}
