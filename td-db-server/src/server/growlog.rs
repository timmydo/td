//! What the writer says of the store's growth (DESIGN.md §16,
//! "Growth"). Each decision is a function of what the writer remembers,
//! what it sees after a pass and the time, so that tests drive them
//! without a server; the writer formats and logs what they return.

use std::time::{Duration, Instant};
use td_db::layout::BLOCK64;

/// "Growth stopped" and "the store is full" are said at most this often.
pub(crate) const SAY_EVERY: Duration = Duration::from_secs(60);

/// `Stats`' `grow_state` values.
pub(crate) const GROW_OFF: u8 = 0;
pub(crate) const GROW_IDLE: u8 = 1;
pub(crate) const GROW_FILLING: u8 = 2;
pub(crate) const GROW_WAITING: u8 = 3;
pub(crate) const GROW_AT_MAX: u8 = 4;

/// A growth's state and target, in blocks, as one word for `Stats`, so
/// that a reading never pairs one with the other's neighbour: the
/// target in bytes, a multiple of 8 KiB, with the state in its low
/// bits.
pub(crate) fn pack(state: u8, target: u64) -> u64 {
    target.saturating_mul(BLOCK64) | u64::from(state & 7)
}

/// [`pack`]'s state and target in bytes.
pub(crate) fn unpack(word: u64) -> (u8, u64) {
    ((word & 7) as u8, word & !(BLOCK64 - 1))
}

/// What the writer remembers of the growth, across generations as the
/// engine's growth is. Sizes are blocks.
pub(crate) struct GrowLog {
    /// When the growth under way started.
    started: Option<Instant>,
    /// The published count last seen.
    published: u64,
    /// The target last seen, 0 when none.
    target: u64,
    /// When "growth stopped" was last said, in this growth.
    stopped_said: Option<Instant>,
    /// "At max-size" has been said, or need not be.
    at_max_said: bool,
    /// "Space is low" has been said, and usable has not since been over
    /// twice the threshold.
    low_said: bool,
    /// When "the store is full" was last said.
    full_said: Option<Instant>,
    /// `space_refusals` when last looked at.
    refusals: u64,
}

/// What the writer sees at the end of a pass. Sizes are blocks.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seen {
    pub published: u64,
    /// Filled past `published`.
    pub unpublished: u64,
    /// The least growth a checkpoint publishes: an idle store with less
    /// unpublished keeps it until a later growth.
    pub least: u64,
    /// One of the `GROW_*` states.
    pub state: u8,
    /// The growth's target, 0 when none.
    pub target: u64,
    pub max: u64,
    /// Whether the store grows by itself (`grow-step` not 0).
    pub automatic: bool,
    /// What ordinary writes can still take, and the threshold
    /// automatic growth starts under.
    pub usable: u64,
    pub low: u64,
    /// `space_refusals` now.
    pub refusals: u64,
}

/// A line to say. Sizes are blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Say {
    /// A growth was published: the size, and how long since it started.
    Grew { size: u64, ms: Option<u128> },
    /// A growth under way has a larger target.
    Raised { target: u64 },
    /// The store will not grow again: at `max`, or within the least
    /// growth of it at `size`.
    AtMax { max: u64, size: u64 },
    /// Little room is left, and the store cannot grow.
    Low { usable: u64, size: u64 },
    /// A request was refused for space, and the store cannot grow.
    Full { refusals: u64 },
}

/// What an orderly stop leaves of a growth, to say. Sizes are blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Left {
    /// A growth to `target` stopped at `filled`, `unpublished` of it
    /// past the store's size, which its last checkpoint could not
    /// publish.
    Short {
        target: u64,
        filled: u64,
        unpublished: u64,
    },
    /// `blocks` filled past the store's size, which its last checkpoint
    /// could not publish, with no growth under way.
    Unpublished { blocks: u64 },
}

/// What a stop leaves, after its last checkpoint, with `published` and
/// `filled` blocks and the growth's `target`, if one is under way.
pub(crate) fn left(published: u64, filled: u64, target: Option<u64>) -> Option<Left> {
    match target {
        Some(target) if target > filled => Some(Left::Short {
            target,
            filled,
            unpublished: filled.saturating_sub(published),
        }),
        _ if filled > published => Some(Left::Unpublished {
            blocks: filled - published,
        }),
        _ => None,
    }
}

impl GrowLog {
    /// At a start with `published` blocks; `at_max_said` when the start
    /// has already said why the store will not grow.
    pub(crate) fn new(published: u64, at_max_said: bool) -> Self {
        Self {
            started: None,
            published,
            target: 0,
            stopped_said: None,
            at_max_said,
            low_said: false,
            full_said: None,
            refusals: 0,
        }
    }

    /// A growth toward `target` started at `now`: its first refused
    /// fill will be said.
    pub(crate) fn started(&mut self, target: u64, now: Instant) {
        self.started = Some(now);
        self.target = target;
        self.stopped_said = None;
    }

    /// The admin ended the growth under way.
    pub(crate) fn ended(&mut self) {
        self.target = 0;
    }

    /// A fill was refused at `now`: whether to say so, at a growth's
    /// first refusal and then at most once a minute.
    pub(crate) fn refused(&mut self, now: Instant) -> bool {
        let say = self
            .stopped_said
            .is_none_or(|t| now.saturating_duration_since(t) >= SAY_EVERY);
        if say {
            self.stopped_said = Some(now);
        }
        say
    }

    /// The lines a pass's end says, given `s` seen at `now`.
    pub(crate) fn seen(&mut self, s: &Seen, now: Instant) -> [Option<Say>; 5] {
        let mut out = [None; 5];
        if s.published > self.published {
            self.published = s.published;
            out[0] = Some(Say::Grew {
                size: s.published,
                ms: self
                    .started
                    .map(|t| now.saturating_duration_since(t).as_millis()),
            });
        }
        if s.state == GROW_FILLING && self.target != 0 && s.target > self.target {
            out[1] = Some(Say::Raised { target: s.target });
        }
        if s.target != 0 || s.state == GROW_IDLE || s.state == GROW_AT_MAX {
            self.target = s.target;
        }
        // Idle with nothing a checkpoint would publish: the growth is
        // over, and a later publish is another's.
        if (s.state == GROW_IDLE && s.unpublished < s.least) || s.state == GROW_AT_MAX {
            self.started = None;
        }
        if s.state == GROW_AT_MAX && !self.at_max_said {
            self.at_max_said = true;
            out[2] = Some(Say::AtMax {
                max: s.max,
                size: s.published,
            });
        }
        let cannot = matches!(s.state, GROW_OFF | GROW_AT_MAX | GROW_WAITING)
            || (!s.automatic && s.state != GROW_FILLING);
        if cannot && s.usable < s.low && !self.low_said {
            self.low_said = true;
            out[3] = Some(Say::Low {
                usable: s.usable,
                size: s.published,
            });
        } else if s.usable > s.low.saturating_mul(2) {
            self.low_said = false;
        }
        if s.refusals > self.refusals {
            self.refusals = s.refusals;
            let due = self
                .full_said
                .is_none_or(|t| now.saturating_duration_since(t) >= SAY_EVERY);
            if cannot && due {
                self.full_said = Some(now);
                out[4] = Some(Say::Full {
                    refusals: s.refusals,
                });
            }
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const IDLE: Seen = Seen {
        published: 1024,
        unpublished: 0,
        least: 256,
        state: GROW_IDLE,
        target: 0,
        max: 4096,
        automatic: true,
        usable: 500,
        low: 256,
        refusals: 0,
    };

    fn said(l: &mut GrowLog, s: Seen, now: Instant) -> Vec<Say> {
        l.seen(&s, now).into_iter().flatten().collect()
    }

    #[test]
    fn state_and_target_pack_into_one_word() {
        for (state, target) in [
            (GROW_OFF, 0),
            (GROW_IDLE, 0),
            (GROW_FILLING, 2048),
            (GROW_WAITING, 0),
            (
                GROW_WAITING,
                td_db::store::ceiling(td_db::freeset::Layout::REAL),
            ),
            (GROW_AT_MAX, 0),
        ] {
            assert_eq!(
                unpack(pack(state, target)),
                (state, target * BLOCK64),
                "{state} {target}"
            );
        }
    }

    #[test]
    fn a_publish_is_said_with_its_time_and_each_step_counts() {
        let t0 = Instant::now();
        let mut l = GrowLog::new(1024, false);
        assert!(said(&mut l, IDLE, t0).is_empty());
        l.started(2048, t0);
        let filling = Seen {
            state: GROW_FILLING,
            target: 2048,
            ..IDLE
        };
        // A checkpoint mid-fill publishes part of it: said, and the
        // growth's start kept for the next.
        let part = Seen {
            published: 1536,
            ..filling
        };
        let ms = Duration::from_millis(250);
        assert_eq!(
            said(&mut l, part, t0 + ms),
            [Say::Grew {
                size: 1536,
                ms: Some(250)
            }]
        );
        let done = Seen {
            published: 2048,
            ..IDLE
        };
        assert_eq!(
            said(&mut l, done, t0 + 2 * ms),
            [Say::Grew {
                size: 2048,
                ms: Some(500)
            }]
        );
        // Idle with nothing filled: the next publish has no start.
        let next = Seen {
            published: 2560,
            ..IDLE
        };
        assert_eq!(
            said(&mut l, next, t0 + 3 * ms),
            [Say::Grew {
                size: 2560,
                ms: None
            }]
        );
        // A growth ended idle with less than the least growth filled:
        // no checkpoint publishes it, so it is over too.
        l.started(3584, t0);
        let short = Seen {
            unpublished: 255,
            ..next
        };
        assert!(said(&mut l, short, t0).is_empty());
        let later = Seen {
            published: 3072,
            ..next
        };
        assert_eq!(
            said(&mut l, later, t0 + ms),
            [Say::Grew {
                size: 3072,
                ms: None
            }]
        );
    }

    #[test]
    fn a_raised_target_is_said_once_and_a_new_growth_is_not_a_raise() {
        let t0 = Instant::now();
        let mut l = GrowLog::new(1024, false);
        l.started(2048, t0);
        let filling = Seen {
            state: GROW_FILLING,
            target: 2048,
            ..IDLE
        };
        assert!(said(&mut l, filling, t0).is_empty());
        let raised = Seen {
            target: 3072,
            ..filling
        };
        assert_eq!(said(&mut l, raised, t0), [Say::Raised { target: 3072 }]);
        assert!(said(&mut l, raised, t0).is_empty());
        // Waiting keeps the target; resuming it is no raise.
        let waiting = Seen {
            state: GROW_WAITING,
            ..raised
        };
        assert!(said(&mut l, waiting, t0).is_empty());
        assert!(said(&mut l, raised, t0).is_empty());
        // Ended by the admin, then a larger growth started: no raise.
        l.ended();
        assert!(said(&mut l, IDLE, t0).is_empty());
        l.started(4096, t0);
        let next = Seen {
            target: 4096,
            ..filling
        };
        assert!(said(&mut l, next, t0).is_empty());
    }

    #[test]
    fn the_maximum_is_said_once_and_not_after_the_start_said_why() {
        let t0 = Instant::now();
        let at = Seen {
            state: GROW_AT_MAX,
            published: 4090,
            ..IDLE
        };
        let mut l = GrowLog::new(4090, false);
        assert_eq!(
            said(&mut l, at, t0),
            [Say::AtMax {
                max: 4096,
                size: 4090
            }]
        );
        assert!(said(&mut l, at, t0).is_empty());
        let mut l = GrowLog::new(4090, true);
        assert!(said(&mut l, at, t0).is_empty());
    }

    /// "Space is low" only while the store cannot grow, once, and again
    /// only after usable has been over twice the threshold.
    #[test]
    fn space_low_is_said_once_until_usable_recovers() {
        let t0 = Instant::now();
        let mut l = GrowLog::new(1024, false);
        let low = Seen {
            usable: 100,
            ..IDLE
        };
        // It can grow: nothing.
        assert!(said(&mut l, low, t0).is_empty());
        for state in [GROW_OFF, GROW_WAITING, GROW_AT_MAX] {
            let mut l = GrowLog::new(1024, true);
            let s = Seen { state, ..low };
            assert_eq!(
                said(&mut l, s, t0),
                [Say::Low {
                    usable: 100,
                    size: 1024
                }],
                "{state}"
            );
        }
        let off = Seen {
            state: GROW_OFF,
            ..low
        };
        assert_eq!(said(&mut l, off, t0).len(), 1);
        assert!(said(&mut l, off, t0).is_empty());
        // Over the threshold but not twice it: still said.
        let some = Seen { usable: 400, ..off };
        assert!(said(&mut l, some, t0).is_empty());
        assert!(said(&mut l, off, t0).is_empty());
        // Over twice it: said again when low again.
        let more = Seen { usable: 513, ..off };
        assert!(said(&mut l, more, t0).is_empty());
        assert_eq!(said(&mut l, off, t0).len(), 1);
    }

    /// `grow-step 0` cannot grow by itself, but while the admin's growth
    /// fills it is growing.
    #[test]
    fn grow_step_0_cannot_grow_but_while_it_fills() {
        let t0 = Instant::now();
        let manual = Seen {
            automatic: false,
            usable: 100,
            ..IDLE
        };
        let filling = Seen {
            state: GROW_FILLING,
            target: 2048,
            ..manual
        };
        let mut l = GrowLog::new(1024, false);
        assert!(said(&mut l, filling, t0).is_empty());
        assert_eq!(said(&mut l, manual, t0).len(), 1);
    }

    /// "The store is full" for a refusal while the store cannot grow, at
    /// most once a minute; a refusal while it can grow starts one.
    #[test]
    fn the_store_is_full_at_most_once_a_minute() {
        let t0 = Instant::now();
        let mut l = GrowLog::new(1024, true);
        let refused = |n: u64, state| Seen {
            refusals: n,
            state,
            ..IDLE
        };
        assert!(said(&mut l, refused(1, GROW_IDLE), t0).is_empty());
        assert_eq!(
            said(&mut l, refused(2, GROW_OFF), t0),
            [Say::Full { refusals: 2 }]
        );
        let s59 = t0 + Duration::from_secs(59);
        assert!(said(&mut l, refused(3, GROW_OFF), s59).is_empty());
        // No new refusal: nothing, however long.
        let s120 = t0 + Duration::from_secs(120);
        assert!(said(&mut l, refused(3, GROW_OFF), s120).is_empty());
        assert_eq!(
            said(&mut l, refused(4, GROW_OFF), s120),
            [Say::Full { refusals: 4 }]
        );
    }

    /// A stop says a growth short of its target, or with none what is
    /// filled and not published, or nothing.
    #[test]
    fn a_stop_says_what_growth_it_leaves() {
        assert_eq!(
            left(2048, 2048, Some(4096)),
            Some(Left::Short {
                target: 4096,
                filled: 2048,
                unpublished: 0
            })
        );
        assert_eq!(
            left(2048, 3072, Some(4096)),
            Some(Left::Short {
                target: 4096,
                filled: 3072,
                unpublished: 1024
            })
        );
        assert_eq!(
            left(2048, 3072, None),
            Some(Left::Unpublished { blocks: 1024 })
        );
        assert_eq!(
            left(2048, 3072, Some(3072)),
            Some(Left::Unpublished { blocks: 1024 })
        );
        assert_eq!(left(2048, 2048, None), None);
        assert_eq!(left(3072, 3072, Some(3072)), None);
    }

    #[test]
    fn a_refused_fill_is_said_first_then_once_a_minute_and_anew_per_growth() {
        let t0 = Instant::now();
        let mut l = GrowLog::new(1024, false);
        l.started(2048, t0);
        assert!(l.refused(t0));
        assert!(!l.refused(t0 + Duration::from_secs(1)));
        assert!(!l.refused(t0 + Duration::from_secs(59)));
        assert!(l.refused(t0 + Duration::from_secs(60)));
        assert!(!l.refused(t0 + Duration::from_secs(61)));
        l.started(3072, t0 + Duration::from_secs(62));
        assert!(l.refused(t0 + Duration::from_secs(63)));
    }
}
