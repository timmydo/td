//! Bounded clipboard transfers. The caller supplies a monotonic clock and
//! performs one nonblocking I/O attempt per callback.

use td_alloc::Reservations;
use td_std::vec::Vec;

pub const MAX_IMAGE_BYTES: usize = 32 << 20;
const CHUNK: usize = 16 * 1024;
const IMAGE_CHUNK: usize = 256 * 1024;
const DEADLINE_MS: u64 = 5000;

#[derive(Debug, Eq, PartialEq)]
pub enum Attempt<E> {
    Count(usize),
    Interrupted,
    Blocked,
    Failed(E),
}

#[derive(Debug, Eq, PartialEq)]
pub enum BeginError {
    Clock,
    Storage,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error<E> {
    Failed,
    Backwards,
    Deadline,
    Length,
    Limit,
    Storage,
    Io(E),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    Pending,
    Complete,
    Failed,
}

struct Clock {
    state: State,
    now: u64,
    deadline: u64,
}

impl Clock {
    fn new(now: u64) -> Result<Self, BeginError> {
        Ok(Self {
            state: State::Pending,
            now,
            deadline: now.checked_add(DEADLINE_MS).ok_or(BeginError::Clock)?,
        })
    }

    fn expired(&self, now: u64) -> bool {
        self.state == State::Pending && now >= self.deadline
    }

    fn done<E>(&mut self, now: u64) -> Result<bool, Error<E>> {
        match self.state {
            State::Complete => return Ok(true),
            State::Failed => return Err(Error::Failed),
            State::Pending => {}
        }
        if now < self.now {
            return Err(Error::Backwards);
        }
        self.now = now;
        if self.expired(now) {
            return Err(Error::Deadline);
        }
        Ok(false)
    }
}

/// Collect bytes until successful EOF. A failed transfer releases its
/// accumulated bytes and cannot be resumed.
pub struct Receiver {
    clock: Clock,
    bytes: Vec<u8>,
    limit: usize,
    scratch: Vec<u8>,
}

impl Receiver {
    pub fn text_in(
        admission: &dyn Reservations,
        now: u64,
        limit: usize,
    ) -> Result<Self, BeginError> {
        Self::new(
            admission,
            now,
            limit.min(crate::clipboard::MAX_BYTES),
            CHUNK,
        )
    }

    pub fn image_in(admission: &dyn Reservations, now: u64) -> Result<Self, BeginError> {
        Self::new(admission, now, MAX_IMAGE_BYTES, IMAGE_CHUNK)
    }

    fn new(
        admission: &dyn Reservations,
        now: u64,
        limit: usize,
        chunk: usize,
    ) -> Result<Self, BeginError> {
        Ok(Self {
            clock: Clock::new(now)?,
            bytes: Vec::new(),
            limit,
            scratch: td_alloc::filled_vec(admission, chunk, 0).map_err(|_| BeginError::Storage)?,
        })
    }

    pub fn expired(&self, now: u64) -> bool {
        self.clock.expired(now)
    }

    /// Interrupted reads count against the four attempts in one turn.
    pub fn step_in<E>(
        &mut self,
        admission: &dyn Reservations,
        now: u64,
        read: impl FnMut(&mut [u8]) -> Attempt<E>,
    ) -> Result<bool, Error<E>> {
        let result = self.read(admission, now, read);
        match result {
            Ok(true) => self.clock.state = State::Complete,
            Ok(false) => {}
            Err(_) => {
                self.clock.state = State::Failed;
                self.bytes = Vec::new();
            }
        }
        result
    }

    fn read<E>(
        &mut self,
        admission: &dyn Reservations,
        now: u64,
        mut read: impl FnMut(&mut [u8]) -> Attempt<E>,
    ) -> Result<bool, Error<E>> {
        if self.clock.done(now)? {
            return Ok(true);
        }
        for _ in 0..4 {
            match read(&mut self.scratch) {
                Attempt::Count(0) => return Ok(true),
                Attempt::Count(count) => {
                    let bytes = self.scratch.get(..count).ok_or(Error::Length)?;
                    let needed = self.bytes.len().saturating_add(count);
                    if needed > self.limit {
                        return Err(Error::Limit);
                    }
                    if needed > self.bytes.capacity() {
                        let want = needed
                            .max(self.bytes.capacity().saturating_mul(2))
                            .min(self.limit);
                        let growth = want - self.bytes.len();
                        td_alloc::reserve_vec_exact(admission, &mut self.bytes, growth)
                            .map_err(|_| Error::Storage)?;
                    }
                    td_alloc::extend_from_slice_in(admission, &mut self.bytes, bytes)
                        .map_err(|_| Error::Storage)?;
                }
                Attempt::Interrupted => continue,
                Attempt::Blocked => break,
                Attempt::Failed(error) => return Err(Error::Io(error)),
            }
        }
        Ok(false)
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        (self.clock.state == State::Complete).then_some(self.bytes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn refusal_at_start_or_after_a_prefix_never_publishes_bytes() {
        let no = Alloc::new(0);
        assert!(matches!(
            Receiver::image_in(&no, 0),
            Err(BeginError::Storage)
        ));
        assert!(matches!(
            Receiver::text_in(&no, u64::MAX, 10),
            Err(BeginError::Clock)
        ));
        let mut rx = Receiver::text_in(&Alloc::new(1), 3, 10).unwrap();
        let mut calls = 0;
        let result = rx.step_in(&Alloc::new(1), 4, |_| {
            calls += 1;
            Attempt::<()>::Count(5)
        });
        assert_eq!(result, Err(Error::Storage));
        assert_eq!(calls, 2);
        assert_eq!(rx.bytes.capacity(), 0);
        assert_eq!(
            rx.step_in(&no, 5, |_| Attempt::<()>::Count(0)),
            Err(Error::Failed)
        );
        assert_eq!(rx.finish(), None);
    }

    #[test]
    fn shared_allowance_covers_scratch_and_every_growth() {
        for budget in [0, 1, 2, 3, usize::MAX] {
            let admission = Alloc::new(budget);
            let result = Receiver::text_in(&admission, 0, 10);
            if budget == 0 {
                assert!(matches!(result, Err(BeginError::Storage)));
                continue;
            }
            let mut rx = result.unwrap();
            let mut calls = 0;
            let result = rx.step_in(&admission, 1, |scratch| {
                calls += 1;
                scratch.first_chunk_mut::<5>().unwrap().fill(calls);
                Attempt::<()>::Count(if calls < 3 { 5 } else { 0 })
            });
            if budget < 3 {
                assert_eq!(result, Err(Error::Storage));
                assert_eq!(calls as usize, budget);
                assert_eq!(rx.finish(), None);
            } else {
                assert_eq!(result, Ok(true));
                assert_eq!(rx.finish().unwrap(), [1, 1, 1, 1, 1, 2, 2, 2, 2, 2]);
            }
        }
    }

    #[test]
    fn reads_are_bounded_and_only_eof_completes_the_transfer() {
        let budget = Alloc::new(2);
        let mut rx = Receiver::text_in(&budget, 5, 3).unwrap();
        let mut calls = 0;
        assert_eq!(
            rx.step_in(&budget, 5, |scratch| {
                calls += 1;
                if calls == 1 {
                    scratch
                        .first_chunk_mut::<3>()
                        .unwrap()
                        .copy_from_slice(b"abc");
                    Attempt::<()>::Count(3)
                } else {
                    Attempt::Interrupted
                }
            }),
            Ok(false)
        );
        assert_eq!(calls, 4);
        assert_eq!(
            rx.step_in(&budget, 6, |_| Attempt::<()>::Count(0)),
            Ok(true)
        );
        assert_eq!(rx.step_in(&budget, 9999, |_| Attempt::Failed(())), Ok(true));
        assert_eq!(rx.finish().unwrap(), b"abc");
    }
}
