//! Preserve send order across worker backpressure and late snapshots.
use crate::{gesture::show, Job, Snapshot};
use td_alloc::Reservations;
use td_std::vec::Vec;

#[derive(Default)]
pub struct Pending {
    /// Actions not yet handed to the worker, oldest first.
    waiting: Vec<Job>,
    /// Actions handed to the worker and not yet answered, oldest first.
    flight: Vec<Job>,
}

pub enum FlushError<E> {
    NoMemory,
    Send(E),
}

impl Pending {
    /// Hand the waiting actions to `send`, oldest first. One it gives
    /// back, the worker's queue full, waits with every newer one for the
    /// next flush; one it takes is in flight until a reply answers it.
    pub fn flush<E>(
        &mut self,
        admission: &impl Reservations,
        mut send: impl FnMut(Job) -> Result<Option<Job>, E>,
    ) -> Result<(), FlushError<E>> {
        if td_alloc::reserve_vec(admission, &mut self.flight, self.waiting.len()).is_err() {
            return Err(FlushError::NoMemory);
        }
        let mut sent = 0;
        let mut result = Ok(());
        for job in &mut self.waiting {
            let Some(outgoing) = job.copy_in(admission) else {
                result = Err(FlushError::NoMemory);
                break;
            };
            match send(outgoing) {
                Ok(None) => sent += 1,
                Ok(Some(back)) => {
                    *job = back;
                    break;
                }
                Err(e) => {
                    result = Err(FlushError::Send(e));
                    break;
                }
            }
        }
        for job in self.waiting.drain(..sent) {
            // The whole batch was admitted before the first send.
            let _ = td_alloc::push_in(admission, &mut self.flight, job);
        }
        result
    }

    /// Whether an action waits or is in flight.
    pub fn pending(&self) -> bool {
        !self.waiting.is_empty() || !self.flight.is_empty()
    }

    fn answered(&mut self, answered: usize) {
        let answered = answered.min(self.flight.len());
        self.flight.drain(..answered);
    }

    /// Overlay outstanding actions in the order the worker will apply them.
    pub fn reconcile(&mut self, snapshot: &mut Snapshot, answered: usize) {
        self.answered(answered);
        for job in self.flight.iter().chain(&self.waiting) {
            show(snapshot, job);
        }
    }

    pub fn unavailable(&mut self, answered: usize) {
        self.answered(answered);
        self.waiting.clear();
    }

    pub fn choosing(&self) -> bool {
        self.flight
            .iter()
            .chain(&self.waiting)
            .any(|job| matches!(job, Job::Choose(_)))
    }

    /// Return false on admission failure, leaving both queue and snapshot intact.
    pub fn enqueue(
        &mut self,
        admission: &impl Reservations,
        snapshot: &mut Snapshot,
        job: Job,
        next: Option<Job>,
    ) -> bool {
        // A level and its unmute are one gesture. Admit both before showing either.
        let needed = core::iter::once(&job)
            .chain(next.as_ref())
            .filter(|job| !self.waiting.iter().any(|waiting| supersedes(job, waiting)))
            .count();
        if td_alloc::reserve_vec(admission, &mut self.waiting, needed).is_err() {
            return false;
        }
        // An earlier toggle may occupy a slot before the new level.
        // Reuse its capacity, but defer the unmute until after the level.
        if let (Job::Level(target, _), Some(unmute @ Job::Mute(other, false))) = (&job, &next) {
            if target == other
                && self
                    .waiting
                    .iter()
                    .take_while(|old| !supersedes(&job, old))
                    .any(|old| supersedes(unmute, old))
            {
                self.waiting.retain(|old| !supersedes(unmute, old));
            }
        }
        for job in core::iter::once(job).chain(next) {
            show(snapshot, &job);
            if let Some(slot) = self
                .waiting
                .iter_mut()
                .find(|waiting| supersedes(&job, waiting))
            {
                *slot = job;
            } else {
                let _ = td_alloc::push_in(admission, &mut self.waiting, job);
            }
        }
        true
    }
}

fn supersedes(new: &Job, old: &Job) -> bool {
    match (new, old) {
        (Job::Choose(_), Job::Choose(_)) => true,
        (Job::Level(one, _), Job::Level(two, _)) | (Job::Mute(one, _), Job::Mute(two, _)) => {
            one == two
        }
        _ => false,
    }
}
