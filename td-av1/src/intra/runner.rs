//! Row scheduling and shared state provided by the encoder's caller.
use super::{Band, Error, Geometry, Kept, Wave};
use core::cell::{RefCell, RefMut};
use core::ops::DerefMut;
use td_std::vec::Vec;

/// Exclusive access to one piece of a wavefront. The encoder never locks
/// a cell recursively or runs a caller's job while holding a guard.
pub trait Lock<T>: Sized {
    type Guard<'a>: DerefMut<Target = T>
    where
        Self: 'a,
        T: 'a;

    fn new(value: T) -> Self;
    fn lock(&self) -> Self::Guard<'_>;
    fn get_mut(&mut self) -> &mut T;
    fn into_inner(self) -> T;
}

/// Start jobs from the end of the queue, run each exactly once, and join
/// all jobs before returning. A row can wait for jobs later in the queue.
pub trait Runner: Sized {
    type Lock<T>: Lock<T>;
    type Signal: Default;

    /// Return the progress guard once this row's predecessor is ready.
    /// Parallel runners must recheck the predicate under the same lock
    /// after each wake. A serial runner has completed the predecessor.
    fn wait_while<'a, T>(
        signal: &Self::Signal,
        progress: &'a Self::Lock<T>,
        pending: impl Fn(&T) -> bool,
    ) -> <Self::Lock<T> as Lock<T>>::Guard<'a>;
    fn notify_all(signal: &Self::Signal);
    fn run(jobs: Vec<Job<'_, Self>>, threads: usize);
}

pub(super) struct Batch<'a, R: Runner> {
    pub(super) admission: &'a (dyn td_alloc::Reservations + Sync),
    pub(super) first: usize,
    pub(super) rows: &'a [[Band; 3]],
    pub(super) geometry: &'a Geometry,
    pub(super) qindex: u8,
    pub(super) kept: &'a R::Lock<Option<Kept>>,
    pub(super) failure: &'a R::Lock<Option<Error>>,
}

/// One tile row. Running the job searches it and records any error for
/// the batch to return after all jobs join.
pub struct Job<'a, R: Runner> {
    row: usize,
    wave: &'a Wave<R>,
    batch: &'a Batch<'a, R>,
}

impl<'a, R: Runner> Job<'a, R> {
    pub(super) fn new(row: usize, wave: &'a Wave<R>, batch: &'a Batch<'a, R>) -> Self {
        Self { row, wave, batch }
    }

    pub fn run(self) {
        let batch = self.batch;
        if let Some(planes) = batch.rows.get(self.row) {
            if let Err(error) = self.wave.search(
                self.row,
                batch.first + self.row,
                planes,
                batch.geometry,
                batch.qindex,
                batch.kept,
                batch.admission,
            ) {
                *batch.failure.lock() = Some(error);
            }
        }
    }
}

/// Runs the queue on the calling thread, in dependency order.
pub struct InOrder;

impl<T> Lock<T> for RefCell<T> {
    type Guard<'a>
        = RefMut<'a, T>
    where
        T: 'a;

    fn new(value: T) -> Self {
        Self::new(value)
    }
    fn lock(&self) -> Self::Guard<'_> {
        self.borrow_mut()
    }
    fn get_mut(&mut self) -> &mut T {
        self.get_mut()
    }
    fn into_inner(self) -> T {
        self.into_inner()
    }
}

impl Runner for InOrder {
    type Lock<T> = RefCell<T>;
    type Signal = ();

    fn wait_while<'a, T>(
        _: &(),
        progress: &'a RefCell<T>,
        _: impl Fn(&T) -> bool,
    ) -> RefMut<'a, T> {
        progress.borrow_mut()
    }

    fn notify_all(_: &()) {}

    fn run(jobs: Vec<Job<'_, Self>>, _: usize) {
        for job in jobs.into_iter().rev() {
            job.run();
        }
    }
}
