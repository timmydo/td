//! Requests refused for want of blocks, held while a growth may give
//! them (DESIGN.md §16, "Growth"). Each waits on its own connection's
//! thread, with nothing locked but its slot at most, and asks again when
//! the writer says that something changed: so none waits in the writer's
//! queue, and no more than the connections wait.

use super::{lock, TICK};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use td_db::error::{Error, BUSY_SPACE_WAIT};

/// How long an upload may be held: 9 s. Its own timeout says how long it
/// may live, not how long its client waits for an answer: td-mta waits
/// 10 s, then gives up the connection. A held one keeps its connection and
/// one of its role's uploads though its client has gone.
pub(crate) const UPLOAD_HOLD: Duration = Duration::from_secs(9);

/// Whether `e` refuses a request for want of blocks that a growth gives.
pub(crate) fn short(e: &Error) -> bool {
    matches!(e, Error::Space | Error::Busy(BUSY_SPACE_WAIT))
}

/// What the writer's last pass left.
#[derive(Default)]
struct State {
    passes: u64,
    /// Passes after which a refused request should ask again.
    turns: u64,
    /// The growth may give room, and is filling.
    gives: bool,
    filling: bool,
    waiting: usize,
}

#[derive(Default)]
pub(crate) struct Room {
    state: Mutex<State>,
    moved: Condvar,
}

impl Room {
    /// To give [`Room::wait`], read before a request is tried.
    pub(crate) fn turns(&self) -> u64 {
        lock(&self.state).turns
    }

    /// The writer's pass ends: whether refused requests should ask again,
    /// whether the growth may give them room, and whether it is filling.
    pub(crate) fn passed(&self, turn: bool, gives: bool, filling: bool) {
        let mut s = lock(&self.state);
        s.passes = s.passes.wrapping_add(1);
        s.turns = s.turns.wrapping_add(u64::from(turn));
        s.gives = gives;
        s.filling = filling;
        if s.waiting > 0 {
            drop(s);
            self.moved.notify_all();
        }
    }

    /// Hold a request refused for want of blocks, tried since `turns` was
    /// read: true to try it again, false to answer the refusal, as no
    /// growth gives it room, `until` has passed or `gone` says so.
    pub(crate) fn wait(&self, turns: u64, until: Instant, gone: &dyn Fn() -> bool) -> bool {
        let mut s = lock(&self.state);
        let refused = s.passes;
        s.waiting += 1;
        let again = loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || gone() {
                break false;
            }
            if s.turns != turns {
                break true;
            }
            // Only a wait for the filesystem that ends turns this.
            if s.passes > 0 && !s.gives {
                break false;
            }
            // A pass begun since the refusal took its need: with no
            // growth filling, the need is met or something else is.
            if !s.filling && s.passes.wrapping_sub(refused) >= 2 {
                break true;
            }
            s = match self.moved.wait_timeout(s, left.min(TICK)) {
                Ok((s, _)) => s,
                Err(p) => p.into_inner().0,
            };
        };
        s.waiting -= 1;
        again
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(30)
    }

    /// Held while the growth fills, a request asks again only when told
    /// to, also of a turn that came before it waits.
    #[test]
    fn a_request_is_held_until_a_turn() {
        let r = Room::default();
        r.passed(false, true, true);
        let turns = r.turns();
        for _ in 0..5 {
            r.passed(false, true, true);
        }
        assert!(!r.wait(turns, soon(), &|| false));
        r.passed(true, true, true);
        assert!(r.wait(turns, Instant::now() + LONG, &|| false));
        let turns = r.turns();
        std::thread::scope(|s| {
            let h = s.spawn(|| r.wait(turns, Instant::now() + LONG, &|| false));
            while lock(&r.state).waiting == 0 {
                std::thread::yield_now();
            }
            r.passed(false, true, true);
            r.passed(true, true, true);
            assert!(matches!(h.join(), Ok(true)));
        });
        assert_eq!(lock(&r.state).waiting, 0);
    }

    /// With no growth to give it room, or its connection's generation at
    /// an end, it is answered at once.
    #[test]
    fn a_request_that_no_growth_serves_is_not_held() {
        let r = Room::default();
        r.passed(false, false, false);
        let began = Instant::now();
        assert!(!r.wait(r.turns(), began + LONG, &|| false));
        r.passed(false, true, true);
        assert!(!r.wait(r.turns(), began + LONG, &|| true));
        assert!(began.elapsed() < LONG);
    }

    /// With no growth filling yet, it asks again once a pass that began
    /// after the refusal has ended.
    #[test]
    fn a_request_asks_again_after_a_pass_that_started_nothing() {
        let r = Room::default();
        r.passed(false, true, false);
        let turns = r.turns();
        assert!(!r.wait(turns, soon(), &|| false));
        std::thread::scope(|s| {
            let h = s.spawn(|| r.wait(turns, Instant::now() + LONG, &|| false));
            while lock(&r.state).waiting == 0 {
                std::thread::yield_now();
            }
            r.passed(false, true, false);
            r.passed(false, true, false);
            assert!(matches!(h.join(), Ok(true)));
        });
    }
}
