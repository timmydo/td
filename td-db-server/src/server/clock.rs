//! The serving process's clocks (DESIGN.md §16, "Wake hints, clock,
//! observation").
use std::sync::{Mutex, PoisonError};
#[cfg(test)]
use std::{
    cell::Cell,
    sync::atomic::{AtomicI64, Ordering},
};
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
    /// Held while the clocks are read, so that the readings of two threads
    /// are followed in the order in which they were made.
    seen: Mutex<Seen>,
    #[cfg(test)]
    ahead_ms: &'static AtomicI64,
}

impl Reading {
    /// Longer than this in milliseconds, and the thread had to wait.
    const LONG: i64 = 10;

    fn is_long(&self) -> bool {
        self.after.saturating_sub(self.before) > Self::LONG
    }
}

/// What the readings so far say.
#[derive(Debug, Eq, PartialEq)]
struct Seen {
    /// The wall clock less the monotonic one is from `least` to `most`, in
    /// milliseconds: how closely depends on how long a reading took.
    least: i64,
    most: i64,
    jumped: bool,
}

/// The wall clock, and the monotonic one before and after it was read.
struct Reading {
    before: i64,
    wall: i64,
    after: i64,
}

impl Seen {
    fn new(read: &Reading) -> Self {
        Self {
            least: read.wall.saturating_sub(read.after),
            most: read.wall.saturating_sub(read.before),
            jumped: false,
        }
    }

    /// What the wall clock says. Once it jumped ahead by more than
    /// `jump_ms`, that goes on from before the jump.
    fn follow(&mut self, read: &Reading, jump_ms: i64) -> i64 {
        let new = Self::new(read);
        // A thread that waited between two readings is no jump.
        self.jumped |= new.least > self.most.saturating_add(jump_ms);
        if self.jumped {
            return read.before.saturating_add(self.least);
        }
        // It may hide a jump, which the next one shows.
        if read.is_long() {
            return read.wall.min(read.after.saturating_add(self.most));
        }
        let (least, most) = (self.least.max(new.least), self.most.min(new.most));
        *self = if least <= most {
            Self { least, most, ..new }
        } else {
            new
        };
        read.wall
    }
}

impl ServerClock {
    pub(crate) fn new(jump_ms: u32) -> Self {
        let mut clock = Self {
            system: SystemClock::new(),
            jump_ms: i64::from(jump_ms),
            seen: Mutex::new(Seen {
                least: 0,
                most: 0,
                jumped: false,
            }),
            #[cfg(test)]
            ahead_ms: AHEAD_MS.get(),
        };
        clock.seen = Mutex::new(Seen::new(&clock.read()));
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

    /// Read both, again if the thread had to wait meanwhile. On a machine
    /// with too much work the last one is long too.
    fn read(&self) -> Reading {
        let read = || {
            // In this order.
            let before = self.passed();
            let wall = self.wall();
            Reading {
                before,
                wall,
                after: self.passed(),
            }
        };
        let mut last = read();
        for _ in 0..10 {
            if !last.is_long() {
                break;
            }
            last = read();
        }
        last
    }

    /// What the wall clock says, and whether it never jumped ahead.
    fn look(&self) -> (i64, bool) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let wall = seen.follow(&self.read(), self.jump_ms);
        (wall, !seen.jumped)
    }

    /// Whether the wall clock never jumped ahead, as far as it was read.
    /// Once it did, `wall_ms` goes on from before the jump.
    pub(crate) fn in_step(&self) -> bool {
        self.jump_ms == 0 || self.look().1
    }
}

impl Clock for ServerClock {
    fn wall_ms(&self) -> i64 {
        if self.jump_ms == 0 {
            return self.wall();
        }
        self.look().0
    }

    fn monotonic_ns(&self) -> u64 {
        self.system.monotonic_ns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JUMP: i64 = 300_000;

    fn seen() -> Seen {
        Seen::new(&read(0, 1_000_000, 0))
    }

    fn read(before: i64, wall: i64, after: i64) -> Reading {
        Reading {
            before,
            wall,
            after,
        }
    }

    #[test]
    fn a_clock_that_jumps_ahead_goes_on_as_if_it_had_not() {
        let mut s = seen();
        let mut at = |passed, wall| s.follow(&read(passed, wall, passed), JUMP);
        assert_eq!(at(10, 1_000_010), 1_000_010);
        // One that is set right by less, forward or back, is followed.
        assert_eq!(at(20, 1_300_020), 1_300_020);
        assert_eq!(at(30, 1_600_030), 1_600_030);
        assert_eq!(at(40, 40), 40);
        assert_eq!(at(50, 300_051), 50);
        // It stays so, whatever the clock says then.
        assert_eq!(at(1_000, 1_000), 1_000);
        assert_eq!(at(2_000, 900_000), 2_000);
        assert!(s.jumped);
    }

    /// A thread may wait for any time before each of its readings.
    #[test]
    fn a_reading_that_took_long_neither_is_a_jump_nor_hides_one() {
        const LONG: i64 = 10 * JUMP;
        // The wall clock is always 1,000,000 ahead of the monotonic one.
        for (before, at, after) in [(0, LONG, LONG), (0, 0, LONG), (0, JUMP, LONG)] {
            for first in [read(before, at + 1_000_000, after), read(0, 1_000_000, 0)] {
                let mut s = Seen::new(&first);
                s.follow(&read(before, at + 1_000_000, after), JUMP);
                s.follow(&read(after, after + 1_000_000, after), JUMP);
                assert!(!s.jumped);
                assert_eq!((s.least, s.most), (1_000_000, 1_000_000));
                let ahead = after + 1_000_001 + JUMP;
                assert_eq!(
                    s.follow(&read(after, ahead, after), JUMP),
                    after + 1_000_000
                );
                assert!(s.jumped);
            }
        }
    }

    #[test]
    fn a_jump_during_or_after_a_long_reading_is_seen() {
        // It came right before the wall clock was read.
        let mut s = seen();
        let ahead = 1_000_000 + JUMP + 50;
        let told = s.follow(&read(1_000, 1_000 + ahead, 1_100), JUMP);
        assert_eq!((told, s.jumped), (1_001_100, false));
        assert_eq!(
            s.follow(&read(1_200, 1_200 + ahead, 1_200), JUMP),
            1_001_200
        );
        assert!(s.jumped);
        // It came after one that a millisecond's rounding made another.
        let mut s = seen();
        s.follow(&read(0, 1_000_000 + 101, 100), JUMP);
        s.follow(&read(200, 200 + ahead, 200), JUMP);
        assert!(s.jumped);
    }

    #[test]
    fn a_clock_without_a_limit_is_followed_anywhere() {
        let c = ServerClock::new(0);
        let wall = SystemClock::new().wall_ms();
        assert!(c.wall_ms().abs_diff(wall) < 60_000);
        assert!(c.in_step());
        let far = |c: &ServerClock| {
            *c.seen.lock().unwrap_or_else(PoisonError::into_inner) =
                Seen::new(&read(0, wall - i64::from(u32::MAX), 0));
        };
        far(&c);
        assert!(c.in_step() && c.wall_ms().abs_diff(wall) < 60_000);
        let c = ServerClock::new(1_000);
        far(&c);
        assert!(!c.in_step() && c.wall_ms().abs_diff(wall) > 60_000);
    }

    /// Threads that read it while it jumps never see the time after it.
    #[test]
    fn no_thread_brings_the_time_after_a_jump_back() {
        static AHEAD: AtomicI64 = AtomicI64::new(0);
        let old = AHEAD_MS.replace(&AHEAD);
        let c = ServerClock::new(300_000);
        AHEAD_MS.set(old);
        let before = c.wall_ms();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while c.in_step() {}
                    for _ in 0..1_000 {
                        assert!(!c.in_step() && c.wall_ms() < before + 300_000);
                    }
                });
            }
            AHEAD.store(3_600_000, Ordering::SeqCst);
        });
    }
}
