//! Bounded clipboard transfers. The caller supplies a monotonic clock and
//! performs one nonblocking I/O attempt per callback.

use crate::clipboard::OwnedText;
use td_alloc::Reservations;
use td_std::{sync::Arc, vec::Vec};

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

/// The legacy and budget-owned sources use the same transfer lifecycle.
pub enum Source {
    Legacy(Arc<str>),
    Owned(OwnedText),
}
impl Source {
    pub fn try_clone(&self) -> Result<Self, td_alloc::BudgetError> {
        match self {
            Self::Legacy(text) => Ok(Self::Legacy(Arc::clone(text))),
            Self::Owned(text) => Ok(Self::Owned(text.try_clone()?)),
        }
    }
}
impl core::ops::Deref for Source {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            Self::Legacy(text) => text,
            Self::Owned(text) => text,
        }
    }
}

/// An offered payload and a bounded write cursor. A successful final
/// write completes in the same turn, even on the fourth attempt.
pub struct Sender {
    source: Source,
    offset: usize,
    clock: Clock,
}

impl Sender {
    /// Reject oversized text and deadlines that cannot be represented.
    pub fn new(source: Source, now: u64) -> Option<Self> {
        if source.len() > crate::clipboard::MAX_BYTES {
            return None;
        }
        Some(Self {
            source,
            offset: 0,
            clock: Clock::new(now).ok()?,
        })
    }

    pub fn expired(&self, now: u64) -> bool {
        self.clock.expired(now)
    }

    /// Finish the endpoint exactly once on completion or error. A failure
    /// to restore it takes precedence over any write error.
    pub fn step<D, E>(
        &mut self,
        now: u64,
        destination: &mut D,
        mut write: impl FnMut(&mut D, &[u8]) -> Attempt<E>,
        finish: impl FnOnce(&mut D) -> Result<(), E>,
    ) -> Result<bool, Error<E>> {
        match self.clock.state {
            State::Complete => return Ok(true),
            State::Failed => return Err(Error::Failed),
            State::Pending => {}
        }
        let result = self.write(now, |bytes| write(destination, bytes));
        if matches!(result, Ok(false)) {
            return result;
        }
        self.clock.state = State::Failed;
        finish(destination).map_err(Error::Io)?;
        if result.is_ok() {
            self.clock.state = State::Complete;
        }
        result
    }

    fn write<E>(
        &mut self,
        now: u64,
        mut write: impl FnMut(&[u8]) -> Attempt<E>,
    ) -> Result<bool, Error<E>> {
        self.clock.done(now)?;
        for _ in 0..4 {
            if self.offset == self.source.len() {
                return Ok(true);
            }
            let end = self.offset.saturating_add(CHUNK).min(self.source.len());
            let bytes = self
                .source
                .as_bytes()
                .get(self.offset..end)
                .ok_or(Error::Length)?;
            match write(bytes) {
                Attempt::Count(count) if count > 0 && count <= bytes.len() => self.offset += count,
                Attempt::Count(_) => return Err(Error::Length),
                Attempt::Interrupted => continue,
                Attempt::Blocked => break,
                Attempt::Failed(error) => return Err(Error::Io(error)),
            }
        }
        Ok(self.offset == self.source.len())
    }
}

/// Streaming and buffered consumers share the same clock and work bound.
/// A failed callback permanently closes admission, including after a prefix.
pub struct ReadPump {
    clock: Clock,
    scratch: Vec<u8>,
}

impl ReadPump {
    pub fn text_in(admission: &dyn Reservations, now: u64) -> Result<Self, BeginError> {
        Self::new(admission, now, CHUNK)
    }
    fn new(admission: &dyn Reservations, now: u64, chunk: usize) -> Result<Self, BeginError> {
        Ok(Self {
            clock: Clock::new(now)?,
            scratch: td_alloc::filled_vec(admission, chunk, 0).map_err(|_| BeginError::Storage)?,
        })
    }
    pub fn expired(&self, now: u64) -> bool {
        self.clock.expired(now)
    }
    pub fn complete(&self) -> bool {
        self.clock.state == State::Complete
    }
    pub fn step<E>(
        &mut self,
        now: u64,
        check: impl FnOnce() -> Result<(), E>,
        mut read: impl FnMut(&mut [u8]) -> Attempt<E>,
        mut push: impl FnMut(&[u8]) -> Result<(), Error<E>>,
    ) -> Result<bool, Error<E>> {
        let result = (|| {
            if self.clock.done(now)? {
                return Ok(true);
            }
            check().map_err(Error::Io)?;
            for _ in 0..4 {
                match read(&mut self.scratch) {
                    Attempt::Count(0) => return Ok(true),
                    Attempt::Count(n) => push(self.scratch.get(..n).ok_or(Error::Length)?)?,
                    Attempt::Interrupted => continue,
                    Attempt::Blocked => break,
                    Attempt::Failed(error) => return Err(Error::Io(error)),
                }
            }
            Ok(false)
        })();
        self.clock.state = match result {
            Ok(true) => State::Complete,
            Ok(false) => State::Pending,
            Err(_) => State::Failed,
        };
        result
    }
}

/// Collect bytes until successful EOF. A failed transfer releases its
/// accumulated bytes and cannot be resumed.
pub struct Receiver {
    pump: ReadPump,
    bytes: Vec<u8>,
    limit: usize,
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
            pump: ReadPump::new(admission, now, chunk)?,
            bytes: Vec::new(),
            limit,
        })
    }

    pub fn expired(&self, now: u64) -> bool {
        self.pump.expired(now)
    }

    /// Interrupted reads count against the four attempts in one turn.
    pub fn step_in<E>(
        &mut self,
        admission: &dyn Reservations,
        now: u64,
        read: impl FnMut(&mut [u8]) -> Attempt<E>,
    ) -> Result<bool, Error<E>> {
        let limit = self.limit;
        let buffer = &mut self.bytes;
        let result = self.pump.step(
            now,
            || Ok(()),
            read,
            |bytes| {
                let needed = buffer.len().saturating_add(bytes.len());
                if needed > limit {
                    return Err(Error::Limit);
                }
                if needed > buffer.capacity() {
                    let want = needed.max(buffer.capacity().saturating_mul(2)).min(limit);
                    let growth = want - buffer.len();
                    td_alloc::reserve_vec_exact(admission, buffer, growth)
                        .map_err(|_| Error::Storage)?;
                }
                td_alloc::extend_from_slice_in(admission, buffer, bytes)
                    .map_err(|_| Error::Storage)?;
                Ok(())
            },
        );
        if result.is_err() {
            self.bytes = Vec::new();
        }
        result
    }

    pub fn finish(self) -> Option<Vec<u8>> {
        self.pump.complete().then_some(self.bytes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn streaming_refusal_prevents_a_later_read_or_completion() {
        let admission = td_alloc::Alloc::UNLIMITED;
        assert!(matches!(
            ReadPump::text_in(&td_alloc::Alloc::new(0), 0),
            Err(BeginError::Storage)
        ));
        let mut pump = ReadPump::text_in(&admission, 0).unwrap();
        assert_eq!(
            pump.step(0, || Ok(()), |_| Attempt::Count(1), |_| Err(Error::Io(7))),
            Err(Error::Io(7))
        );
        let mut called = false;
        assert_eq!(
            pump.step(
                1,
                || {
                    called = true;
                    Ok::<_, u8>(())
                },
                |_| Attempt::Count(0),
                |_| Ok(())
            ),
            Err(Error::Failed)
        );
        assert!(!called && !pump.complete());
    }

    #[test]
    fn interrupted_writes_count_and_partial_utf8_resumes_at_the_exact_offset() {
        let mut sender = Sender::new(Source::Legacy(Arc::from("猫!")), 9).unwrap();
        let mut out = Vec::new();
        let mut calls = 0;
        assert_eq!(
            sender.step(
                10,
                &mut out,
                |bytes, chunk| {
                    calls += 1;
                    if calls == 1 {
                        bytes.push(*chunk.first().unwrap());
                        Attempt::Count(1)
                    } else {
                        Attempt::Interrupted
                    }
                },
                |_| Err(())
            ),
            Ok(false)
        );
        assert_eq!(calls, 4);
        assert_eq!(
            sender.step(
                11,
                &mut out,
                |bytes, chunk| {
                    bytes.extend_from_slice(chunk);
                    Attempt::Count(chunk.len())
                },
                |_| Ok::<_, ()>(())
            ),
            Ok(true)
        );
        assert_eq!(out, "猫!".as_bytes());
        assert_eq!(
            sender.step(0, &mut out, |_, _| Attempt::Failed(()), |_| Err(())),
            Ok(true)
        );
    }

    #[test]
    fn restoration_failure_wins_and_is_terminal() {
        for reply in [Attempt::Count(1), Attempt::Count(0), Attempt::Failed(1)] {
            let mut sender = Sender::new(Source::Legacy(Arc::from("a")), 0).unwrap();
            let mut once = Some(reply);
            assert_eq!(
                sender.step(1, &mut (), |_, _| once.take().unwrap(), |_| Err(2)),
                Err(Error::Io(2))
            );
            assert_eq!(
                sender.step(2, &mut (), |_, _| Attempt::Failed(3), |_| Err(4)),
                Err(Error::Failed)
            );
        }
    }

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
