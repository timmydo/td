//! Wake hints (DESIGN.md §16): one in-memory counter a channel, each
//! starting at a random value when the server starts so that a restart
//! reads as a wake; a commit that `notify`s a channel increments it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use td_db_client::wire::WAIT_CHANNELS;

pub struct Wake {
    counters: [AtomicU64; WAIT_CHANNELS],
    lock: Mutex<()>,
    moved: Condvar,
}

impl Wake {
    /// Counters from the random source; `None` if it refuses.
    pub fn new() -> Option<Self> {
        let mut seed = [0u8; 8 * WAIT_CHANNELS];
        td_primitives::random::fill(&mut seed).ok()?;
        let counters = std::array::from_fn(|i| {
            let b = seed.get(8 * i..8 * i + 8).unwrap_or_default();
            let v = <[u8; 8]>::try_from(b).map_or(0, u64::from_le_bytes);
            // Room to count up for ever from wherever it starts.
            AtomicU64::new(v >> 1)
        });
        Some(Self {
            counters,
            lock: Mutex::new(()),
            moved: Condvar::new(),
        })
    }

    pub fn get(&self, channel: u8) -> u64 {
        self.counters
            .get(usize::from(channel))
            .map_or(0, |c| c.load(Ordering::SeqCst))
    }

    /// Increment the channels of `mask`, by declaration index, and wake
    /// every waiter.
    pub fn notify(&self, mask: u64) {
        if mask == 0 {
            return;
        }
        for (i, c) in self.counters.iter().enumerate() {
            if mask & (1u64 << i) != 0 {
                c.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _g = self.lock.lock();
        self.moved.notify_all();
    }

    /// Wake every waiter, as when the server stops.
    pub fn poke(&self) {
        let _g = self.lock.lock();
        self.moved.notify_all();
    }

    /// Block until `ready` holds, a notify, or `d` passes; `ready` is
    /// asked under the lock a notify takes, so none is lost.
    pub fn wait_for(&self, d: Duration, ready: &dyn Fn() -> bool) {
        let g = match self.lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if ready() {
            return;
        }
        let _ = self.moved.wait_timeout(g, d);
    }
}
