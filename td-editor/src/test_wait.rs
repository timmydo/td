//! Waits for another thread's work in unit tests.
//!
//! The file worker does durable I/O: one fsync on a shared disk under
//! parallel check load has taken over twenty seconds. A wait therefore
//! polls its condition and only a hang reaches the bound.

use std::time::{Duration, Instant};

/// Liveness bound: long enough that only a stuck worker reaches it.
pub(crate) const LIVENESS: Duration = Duration::from_secs(120);

/// Polls `done` until it holds, sleeping between polls so a waiting test
/// does not take CPU from the worker it waits on.
pub(crate) fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIVENESS;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{what}: no progress in {LIVENESS:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}
