//! How long the queue waits before it tries again.
pub(crate) mod retry;

/// The minimum retry interval (QUEUE.md section 4): the first automatic retry
/// delay and route backoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryFloor(u64);
impl RetryFloor {
    pub const DEFAULT: Self = Self(300_000);
    /// Retry times in the store are checked against it, which leaves room
    /// for a shorter floor.
    pub const LOWEST_MS: i64 = 1_000;
    #[cfg(test)]
    pub(crate) fn from_seconds(seconds: u64) -> Option<Self> {
        (1..=300)
            .contains(&seconds)
            .then_some(Self(seconds * 1_000))
    }
    pub fn millis(self) -> u64 {
        self.0
    }
}
