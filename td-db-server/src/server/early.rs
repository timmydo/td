//! What stands between a checkpoint that waits and the thread that writes
//! its pages first (DESIGN.md §6, "Written first").

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// Nothing waits.
const NONE: u8 = 0;
/// A checkpoint waits, and no pass over the cache began since.
const ASKED: u8 = 1;
/// One did.
const WRITING: u8 = 2;
/// It is over: the checkpoint may go on.
const WRITTEN: u8 = 3;

/// One checkpoint that waits, or none. Who waits asks and clears, and the
/// checkpoint thread begins and ends each of its passes. A pass that began
/// before the request counts for nothing: it may be past the pages that
/// were written to since.
#[derive(Debug, Default)]
pub(crate) struct Early {
    state: AtomicU8,
    /// The superblock's sequence when it was asked for. A later one is
    /// another checkpoint, whoever took it, which wrote the pages too.
    sequence: AtomicU64,
}

impl Early {
    fn turn(&self, from: u8, to: u8) {
        let _ = self
            .state
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Whether a pass is wanted.
    pub(crate) fn asked(&self) -> bool {
        self.state.load(Ordering::SeqCst) == ASKED
    }

    pub(crate) fn written(&self) -> bool {
        self.state.load(Ordering::SeqCst) == WRITTEN
    }

    pub(crate) fn ask(&self) {
        self.turn(NONE, ASKED);
    }

    pub(crate) fn begins(&self) {
        self.turn(ASKED, WRITING);
    }

    /// The pass went as far as is worth it, or failed, which the checkpoint
    /// then says.
    pub(crate) fn ends(&self) {
        self.turn(WRITING, WRITTEN);
    }

    pub(crate) fn clear(&self) {
        self.state.store(NONE, Ordering::SeqCst);
    }

    /// Whether the writer checkpoints now, the superblock's sequence being
    /// `sequence`: one is `due` or waits, and it may not have its pages
    /// written first, or has.
    pub(crate) fn go_on(&self, sequence: u64, due: bool, may_wait: bool) -> bool {
        if self.sequence.swap(sequence, Ordering::SeqCst) != sequence {
            self.clear();
        }
        let waits = self.state.load(Ordering::SeqCst) != NONE;
        if !due && !waits {
            return false;
        }
        if may_wait && !self.written() {
            self.ask();
            return false;
        }
        self.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATES: [u8; 4] = [NONE, ASKED, WRITING, WRITTEN];

    /// What each event makes of each state, and whether the writer then
    /// checkpoints.
    #[test]
    fn every_event_in_every_state() {
        type Event = fn(&Early) -> bool;
        let table: &[(&str, Event, [u8; 4], [bool; 4])] = &[
            (
                "a pass begins",
                |e| {
                    e.begins();
                    false
                },
                [NONE, WRITING, WRITING, WRITTEN],
                [false; 4],
            ),
            (
                "a pass ends",
                |e| {
                    e.ends();
                    false
                },
                [NONE, ASKED, WRITTEN, WRITTEN],
                [false; 4],
            ),
            (
                "a generation begins",
                |e| {
                    e.clear();
                    false
                },
                [NONE; 4],
                [false; 4],
            ),
            (
                "the writer, none due",
                |e| e.go_on(7, false, true),
                [NONE, ASKED, WRITING, NONE],
                [false, false, false, true],
            ),
            (
                "the writer, one due",
                |e| e.go_on(7, true, true),
                [ASKED, ASKED, WRITING, NONE],
                [false, false, false, true],
            ),
            (
                "the writer, none due, few pages or a full ring",
                |e| e.go_on(7, false, false),
                [NONE; 4],
                [false, true, true, true],
            ),
            (
                "the writer, one due, few pages or a full ring",
                |e| e.go_on(7, true, false),
                [NONE; 4],
                [true; 4],
            ),
            (
                "the writer after another checkpoint",
                |e| e.go_on(8, false, false),
                [NONE; 4],
                [false; 4],
            ),
            (
                "the writer after another checkpoint, one due again",
                |e| e.go_on(8, true, true),
                [ASKED; 4],
                [false; 4],
            ),
        ];
        for (event, run, after, goes) in table {
            for (at, from) in STATES.into_iter().enumerate() {
                let e = Early {
                    state: AtomicU8::new(from),
                    sequence: AtomicU64::new(7),
                };
                assert_eq!(Some(&run(&e)), goes.get(at), "{event}, from {from}");
                let now = e.state.load(Ordering::SeqCst);
                assert_eq!(Some(&now), after.get(at), "{event}, from {from}");
            }
        }
    }

    /// A pass that was under way when the checkpoint was asked for, or when
    /// another took its place, does not let it go on.
    #[test]
    fn only_a_pass_that_began_after_the_request_counts() {
        let e = Early::default();
        e.begins();
        assert!(!e.go_on(0, true, true));
        e.ends();
        assert!(!e.go_on(0, true, true) && e.asked());
        e.begins();
        // An admin's checkpoint, and then another is due.
        assert!(!e.go_on(1, true, true));
        e.ends();
        assert!(!e.go_on(1, true, true) && e.asked());
        e.begins();
        e.ends();
        assert!(e.go_on(1, true, true));
        assert!(!e.go_on(2, false, true));
    }
}
