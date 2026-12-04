//! AV1 export codec with the photo tool's shared worker pool.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
pub use td_av1::intra::{
    av1c, qindex, Error, Geometry, Reconstruction, COLOUR_PRIMARIES, FULL_RANGE,
    MATRIX_COEFFICIENTS, MAX_AXIS, TRANSFER_CHARACTERISTICS,
};
use td_av1::intra::{Job, Lock, Runner};

pub struct PhotoLock<T>(Mutex<T>);

impl<T> Lock<T> for PhotoLock<T> {
    type Guard<'a>
        = MutexGuard<'a, T>
    where
        T: 'a;

    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
    fn lock(&self) -> Self::Guard<'_> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn get_mut(&mut self) -> &mut T {
        self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
    fn into_inner(self) -> T {
        self.0.into_inner().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct PhotoRunner;
impl Runner for PhotoRunner {
    type Lock<T> = PhotoLock<T>;
    type Signal = Condvar;

    fn wait_while<'a, T>(
        signal: &Condvar,
        progress: &'a PhotoLock<T>,
        pending: impl Fn(&T) -> bool,
    ) -> MutexGuard<'a, T> {
        let mut guard = progress.lock();
        while pending(&guard) {
            guard = signal.wait(guard).unwrap_or_else(PoisonError::into_inner);
        }
        guard
    }

    fn notify_all(signal: &Condvar) {
        signal.notify_all();
    }

    fn run(jobs: Vec<Job<'_, Self>>, threads: usize) {
        crate::develop::bands(jobs, threads, Job::run);
    }
}

pub type Encoder = td_av1::intra::Encoder<PhotoRunner>;

const _: () = assert!(MAX_AXIS == crate::image::MAX_AXIS);
const _: () = assert!(td_av1::intra::MAX_THREADS == crate::develop::MAX_THREADS);
