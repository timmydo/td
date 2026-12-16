//! Bounded CPU work for one complete pack. The caller takes the last job.
use std::thread;
use td_git::pack::{Error, Workers, MAX_WORKERS};

pub struct Threads;

/// The calling thread is staging the pack while another runs verification.
pub struct BesideWriter(pub usize);

impl Workers for BesideWriter {
    fn parallelism(&self, _: usize) -> usize {
        self.0.min(MAX_WORKERS).saturating_sub(1).max(1)
    }

    fn run<T: Send>(&self, jobs: &mut [T], work: impl Fn(&mut T) + Sync) -> Result<(), Error> {
        if jobs.len() > self.parallelism(0) {
            return Err(Error::Worker);
        }
        Threads.run(jobs, work)
    }
}

impl Workers for Threads {
    fn parallelism(&self, pack_bytes: usize) -> usize {
        if pack_bytes < 1 << 20 {
            return 1;
        }
        thread::available_parallelism().map_or(1, |n| n.get().min(MAX_WORKERS))
    }

    fn run<T: Send>(&self, jobs: &mut [T], work: impl Fn(&mut T) + Sync) -> Result<(), Error> {
        if jobs.len() > MAX_WORKERS {
            return Err(Error::Worker);
        }
        run(jobs, &work, &|| Some(thread::Builder::new()))
    }
}

fn run<T: Send>(
    jobs: &mut [T],
    work: &(impl Fn(&mut T) + Sync),
    builder: &impl Fn() -> Option<thread::Builder>,
) -> Result<(), Error> {
    if jobs.len() > 1 {
        let result = thread::scope(|scope| {
            let (first, rest) = jobs.split_first_mut()?;
            let worker = builder()?.spawn_scoped(scope, || work(first)).ok()?;
            let local = run(rest, work, builder);
            Some(
                thread::ScopedJoinHandle::join(worker)
                    .map_err(|_| Error::Worker)
                    .and(local),
            )
        });
        if let Some(result) = result {
            return result;
        }
        // No thread started in this scope. Complete this slice locally.
    }
    jobs.iter_mut().for_each(work);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bounded_worker_group_joins_every_job() {
        for count in 0..=2 {
            assert_eq!(BesideWriter(count).parallelism(1 << 20), 1);
        }
        let pool = BesideWriter(MAX_WORKERS + 1);
        assert_eq!(pool.parallelism(1 << 20), MAX_WORKERS - 1);
        let mut staged = [0; MAX_WORKERS - 1];
        assert_eq!(pool.run(&mut staged, |i| *i += 1), Ok(()));
        assert_eq!(staged, [1; MAX_WORKERS - 1]);
        assert_eq!(BesideWriter(2).run(&mut [0; 2], |_| {}), Err(Error::Worker));
        assert_eq!(Threads.parallelism((1 << 20) - 1), 1);
        assert!((1..=MAX_WORKERS).contains(&Threads.parallelism(1 << 20)));
        let mut jobs = [0; MAX_WORKERS + 1];
        assert_eq!(Threads.run(&mut jobs, |_| {}), Err(Error::Worker));
        for n in 0..=MAX_WORKERS {
            let slice = jobs.get_mut(..n).unwrap();
            assert_eq!(Threads.run(slice, |i| *i += 1), Ok(()));
        }
        for (i, value) in jobs.iter().enumerate() {
            assert_eq!(*value, MAX_WORKERS - i);
        }
    }

    #[test]
    fn unavailable_worker_runs_the_whole_suffix_locally() {
        let caller = thread::current().id();
        let mut jobs = [0; 4];
        let work = |item: &mut usize| {
            assert_eq!(thread::current().id(), caller);
            *item += 1;
        };
        assert_eq!(run(&mut jobs, &work, &|| None), Ok(()));
        assert_eq!(jobs, [1; 4]);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn join_siblings_even_when_a_worker_panics() {
        for fail in [0, 1] {
            let mut jobs = [0, 1, 2];
            let result = Threads.run(&mut jobs, |i| {
                let n = *i;
                *i += 1;
                assert_ne!(n, fail);
            });
            assert_eq!(result, Err(Error::Worker));
            assert_eq!(jobs, [1, 2, 3]);
        }
    }
}
