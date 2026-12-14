//! One Wayland request. The host supplies elapsed time since the start
//! of this message and performs the write with the remaining timeout.

use crate::transfer::Attempt;
use core::time::Duration;

#[derive(Debug, Eq, PartialEq)]
pub enum Error<E> {
    Deadline,
    EmptyWrite,
    Excess,
    Io(E),
}

fn remaining<E>(timeout: Duration, elapsed: Duration) -> Result<Duration, Error<E>> {
    timeout
        .checked_sub(elapsed)
        .filter(|d| !d.is_zero())
        .ok_or(Error::Deadline)
}

/// Only the first successful write carries the borrowed right. Retrying
/// a blocked or interrupted attempt never renews the message deadline.
pub fn send<R, E>(
    mut bytes: &[u8],
    mut right: Option<&R>,
    timeout: Duration,
    mut elapsed: impl FnMut() -> Duration,
    mut write: impl FnMut(Duration, &[u8], Option<&R>) -> Attempt<E>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), Error<E>> {
    while !bytes.is_empty() {
        let left = remaining(timeout, elapsed())?;
        match write(left, bytes, right) {
            Attempt::Count(0) => return Err(Error::EmptyWrite),
            Attempt::Count(n) => {
                bytes = bytes.get(n..).ok_or(Error::Excess)?;
                right = None;
            }
            Attempt::Interrupted => continue,
            Attempt::Blocked => sleep(Duration::from_millis(5).min(remaining(timeout, elapsed())?)),
            Attempt::Failed(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    #[test]
    fn the_first_byte_carries_the_right_even_after_retries() {
        let mut calls = Vec::new();
        let mut waits = Vec::new();
        let now = Cell::new(Duration::ZERO);
        let result = send(
            b"abcd",
            Some(&42),
            Duration::from_millis(20),
            || now.get(),
            |left, bytes, right| {
                calls.push((left.as_millis(), bytes.to_vec(), right.copied()));
                match calls.len() {
                    1 => Attempt::<()>::Interrupted,
                    2 | 4 => Attempt::Blocked,
                    3 => Attempt::Count(1),
                    _ => Attempt::Count(bytes.len()),
                }
            },
            |delay| {
                waits.push(delay.as_millis());
                now.set(now.get() + delay);
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(waits, [5, 5]);
        assert_eq!(
            calls,
            [
                (20, b"abcd".to_vec(), Some(42)),
                (20, b"abcd".to_vec(), Some(42)),
                (15, b"abcd".to_vec(), Some(42)),
                (15, b"bcd".to_vec(), None),
                (10, b"bcd".to_vec(), None),
            ]
        );
    }

    #[test]
    fn timeout_between_attempts_never_reattaches_a_right() {
        let mut writes = 0;
        let now = Cell::new(Duration::ZERO);
        let timeout = Duration::from_millis(3);
        let result = send(
            b"xy",
            Some(&1),
            timeout,
            || now.get(),
            |_, _, right| {
                writes += 1;
                if writes == 1 {
                    Attempt::<()>::Count(1)
                } else {
                    assert!(right.is_none());
                    Attempt::Blocked
                }
            },
            |delay| {
                assert_eq!(delay, timeout);
                now.set(delay);
            },
        );
        assert_eq!(result, Err(Error::Deadline));
        assert_eq!(writes, 2);
    }

    #[test]
    fn bad_counts_and_io_failures_are_terminal() {
        for (attempt, error) in [
            (Attempt::Count(0), Error::EmptyWrite),
            (Attempt::Count(2), Error::Excess),
            (Attempt::Failed(9), Error::Io(9)),
        ] {
            let mut result = Some(attempt);
            assert_eq!(
                send::<(), _>(
                    b"x",
                    None,
                    Duration::from_secs(1),
                    || Duration::ZERO,
                    |_, _, _| result.take().unwrap_or(Attempt::Failed(0)),
                    |_| {}
                ),
                Err(error)
            );
            assert!(result.is_none());
        }
    }
}
