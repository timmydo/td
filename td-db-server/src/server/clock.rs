//! The serving process's clocks (DESIGN.md §16, "Wake hints, clock,
//! observation").
#[cfg(test)]
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use td_db::io::{Clock, SystemClock};

#[cfg(test)]
thread_local! {
    /// How far the wall clock of the servers this thread starts is ahead.
    pub(crate) static AHEAD_MS: Cell<&'static AtomicI64> = const {
        static NOT: AtomicI64 = AtomicI64::new(0);
        Cell::new(&NOT)
    };
}

/// The system's clocks, but a wall clock that jumps ahead is not followed.
pub(crate) struct ServerClock {
    system: SystemClock,
    /// How far ahead a jump is one, in milliseconds; 0 follows any.
    jump_ms: i64,
    /// The wall clock less the monotonic one, when last read in step.
    offset_ms: AtomicI64,
    jumped: AtomicBool,
    #[cfg(test)]
    ahead_ms: &'static AtomicI64,
}

impl ServerClock {
    pub(crate) fn new(jump_ms: u32) -> Self {
        let clock = Self {
            system: SystemClock::new(),
            jump_ms: i64::from(jump_ms),
            offset_ms: AtomicI64::new(0),
            jumped: AtomicBool::new(false),
            #[cfg(test)]
            ahead_ms: AHEAD_MS.get(),
        };
        let offset = clock.wall().saturating_sub(clock.passed());
        clock.offset_ms.store(offset, Ordering::SeqCst);
        clock
    }

    fn wall(&self) -> i64 {
        let wall = self.system.wall_ms();
        #[cfg(test)]
        let wall = wall + self.ahead_ms.load(Ordering::SeqCst);
        wall
    }

    fn passed(&self) -> i64 {
        i64::try_from(self.system.monotonic_ns() / 1_000_000).unwrap_or(i64::MAX)
    }

    /// Whether the wall clock never jumped ahead, as far as it was read.
    /// Once it did, `wall_ms` goes on from before the jump.
    pub(crate) fn in_step(&self) -> bool {
        self.jump_ms == 0 || {
            self.wall_ms();
            !self.jumped.load(Ordering::SeqCst)
        }
    }

    /// What the wall clock says, which said `wall` when `passed` had.
    fn follow(&self, passed: i64, wall: i64) -> i64 {
        let steady = passed.saturating_add(self.offset_ms.load(Ordering::SeqCst));
        if wall > steady.saturating_add(self.jump_ms) {
            self.jumped.store(true, Ordering::SeqCst);
        }
        if self.jumped.load(Ordering::SeqCst) {
            return steady;
        }
        self.offset_ms
            .store(wall.saturating_sub(passed), Ordering::SeqCst);
        wall
    }
}

impl Clock for ServerClock {
    fn wall_ms(&self) -> i64 {
        if self.jump_ms == 0 {
            return self.wall();
        }
        let passed = self.passed();
        self.follow(passed, self.wall())
    }

    fn monotonic_ns(&self) -> u64 {
        self.system.monotonic_ns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(jump_ms: u32) -> ServerClock {
        let clock = ServerClock::new(jump_ms);
        clock.offset_ms.store(1_000_000, Ordering::SeqCst);
        clock
    }

    #[test]
    fn a_clock_that_jumps_ahead_goes_on_as_if_it_had_not() {
        let c = clock(300_000);
        assert_eq!(c.follow(10, 1_000_010), 1_000_010);
        // One that is set right by less, forward or back, is followed.
        assert_eq!(c.follow(20, 1_300_020), 1_300_020);
        assert_eq!(c.follow(30, 1_600_030), 1_600_030);
        assert_eq!(c.follow(40, 40), 40);
        assert!(!c.jumped.load(Ordering::SeqCst));
        assert_eq!(c.follow(50, 300_051), 50);
        assert!(c.jumped.load(Ordering::SeqCst));
        // It stays so, whatever the clock says then.
        assert_eq!(c.follow(1_000, 1_000), 1_000);
        assert_eq!(c.follow(2_000, 900_000), 2_000);
    }

    #[test]
    fn a_clock_without_a_limit_is_followed_anywhere() {
        let c = clock(0);
        let far = i64::from(u32::MAX);
        let wall = SystemClock::new().wall_ms();
        assert!(c.wall_ms().abs_diff(wall) < 60_000);
        assert!(c.in_step());
        c.offset_ms.store(wall - far, Ordering::SeqCst);
        assert!(c.in_step() && c.wall_ms().abs_diff(wall) < 60_000);
        assert!(clock(1_000).wall_ms() < 2_000_000);
    }
}
