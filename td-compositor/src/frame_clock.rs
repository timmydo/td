//! When the next vblank is, from the page-flip completions' own timestamps.
//!
//! A cursor change with nothing in flight is committed at a deadline
//! `CURSOR_COMMIT_MARGIN` before the next predicted vblank rather than at
//! once, so a client frame that becomes owed before the deadline rides in
//! the same commit and a cursor change never takes the flip slot from one
//! (td-compositor/DESIGN.md, "Frame clock").
//!
//! The kernel stamps each completion with a CLOCK_MONOTONIC time in the
//! vblank (a driver with precise timestamps uses the end of vblank, which
//! may be after the event is sent). `Instant` is the same clock but cannot
//! be built from a raw time, so the clock keeps the offset between a stamp
//! and the `Instant` its completion was read at, as the least of the recent
//! ones: the delivery whose wake and read added least. A prediction is the
//! newest stamp, mapped through that offset, advanced by whole periods of
//! the stamps' own spacing; it anchors the deadline to the earliest that a
//! completion is seen in the refresh, at or before the latch.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long before a predicted vblank a scheduled cursor commit is made.
/// A nonblocking cursor commit is set up in well under a millisecond on
/// amdgpu and i915; the rest covers the clock thread being woken late
/// under load. Past the vblank the commit lands one later, which is no
/// worse than the immediate commit it replaces.
pub(crate) const CURSOR_COMMIT_MARGIN: Duration = Duration::from_millis(3);

/// A phase older than this is not trusted: the display may have slept,
/// and nothing else says the vblank still runs where it ran.
const PHASE_LIFETIME: Duration = Duration::from_secs(1);

/// How far the stamps' own period may stray from the mode's before the
/// phase is not trusted (a driver whose completions are not vblanks).
/// Within it, the stamps' period is the one predicted with.
const PERIOD_TOLERANCE_PERCENT: u128 = 5;

/// How many recent offsets the least is taken over.
const OFFSETS: usize = 8;

/// One completion's stamp as the kernel reported it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VblankStamp {
    /// CLOCK_MONOTONIC microseconds.
    pub micros: u64,
    /// The CRTC's vblank counter; a driver without vblank interrupts
    /// reports zero on every completion.
    pub sequence: u32,
}

/// Cumulative across changes of phase. One bin per kept deadline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CursorStats {
    deadlines: [u64; 5],
    max_us: u64,
    moves: u64,
    late: u64,
}

impl CursorStats {
    pub(crate) fn tick(&mut self, delay: Duration) {
        let micros = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        self.max_us = self.max_us.max(micros);
        let [a, b, c, d, e] = &mut self.deadlines;
        let bin = match micros {
            0..500 => a,
            500..1_000 => b,
            1_000..2_000 => c,
            2_000..3_000 => d,
            _ => e,
        };
        *bin = bin.saturating_add(1);
    }

    fn presented(&mut self, predicted: u32, actual: u32) {
        if actual == 0 {
            return;
        }
        self.moves = self.moves.saturating_add(1);
        // The CRTC counter wraps. An early completion is not a miss.
        if actual.wrapping_sub(predicted).cast_signed() > 0 {
            self.late = self.late.saturating_add(1);
        }
    }
}

impl std::fmt::Display for CursorStats {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e] = self.deadlines;
        write!(
            out,
            "cursor_deadlines={a},{b},{c},{d},{e} cursor_max_us={} cursor_moves={} cursor_late={}",
            self.max_us, self.moves, self.late
        )
    }
}

#[derive(Clone, Copy)]
struct Sample {
    stamp: VblankStamp,
    read_at: Instant,
}

pub(crate) struct FrameClock {
    base: Instant,
    last: Option<Sample>,
    previous: Option<Sample>,
    /// `read_at - base - stamp` in microseconds, a ring of the newest.
    offsets: [i128; OFFSETS],
    filled: usize,
    next: usize,
    /// Motion can replace the staged move while another is in flight.
    staged_move: Option<u32>,
    queued_move: Option<u32>,
    pub(crate) cursor: CursorStats,
}

impl FrameClock {
    pub(crate) fn new(base: Instant) -> FrameClock {
        FrameClock {
            base,
            last: None,
            previous: None,
            offsets: [0; OFFSETS],
            filled: 0,
            next: 0,
            staged_move: None,
            queued_move: None,
            cursor: CursorStats::default(),
        }
    }

    /// A completion stamped `stamp` was read at `read_at`.
    pub(crate) fn observe(&mut self, stamp: VblankStamp, read_at: Instant) {
        if let Some(predicted) = self.queued_move.take() {
            self.cursor.presented(predicted, stamp.sequence);
        }
        let read = i128::try_from(read_at.saturating_duration_since(self.base).as_micros())
            .unwrap_or(i128::MAX);
        let offset = read.saturating_sub(i128::from(stamp.micros));
        if let Some(slot) = self.offsets.get_mut(self.next) {
            *slot = offset;
        }
        self.next = (self.next + 1) % OFFSETS;
        self.filled = self.filled.saturating_add(1).min(OFFSETS);
        self.previous = self.last;
        self.last = Some(Sample { stamp, read_at });
    }

    /// Forget the phase: the CRTC was modeset or turned off.
    pub(crate) fn reset(&mut self) {
        self.last = None;
        self.previous = None;
        self.staged_move = None;
        self.queued_move = None;
    }

    pub(crate) fn stage_move(&mut self, now: Instant, period: Option<Duration>) {
        self.staged_move = self.next_vblank(now, period).map(|(_, sequence)| sequence);
    }

    pub(crate) fn cancel_move(&mut self) {
        self.staged_move = None;
    }

    /// A primary flip retried without the cursor leaves the move staged.
    pub(crate) fn queued(&mut self, carries_cursor: bool) {
        self.queued_move = if carries_cursor {
            self.staged_move.take()
        } else {
            None
        };
    }

    /// When to commit a cursor change for the next vblank after `now`, on
    /// an output refreshing every `period`: `margin` before it, or `now`
    /// when that is already past. None when no phase is known, which asks
    /// for the commit at once.
    pub(crate) fn commit_deadline(
        &self,
        now: Instant,
        period: Option<Duration>,
        margin: Duration,
    ) -> Option<Instant> {
        let (vblank, _) = self.next_vblank(now, period)?;
        Some(vblank.checked_sub(margin).unwrap_or(now).max(now))
    }

    fn next_vblank(&self, now: Instant, period: Option<Duration>) -> Option<(Instant, u32)> {
        let period = i128::try_from(period?.as_micros())
            .ok()
            .filter(|period| *period > 0)?;
        let (last, previous) = (self.last?, self.previous?);
        // Both completions recent and from a counter that runs: a driver
        // without vblanks, a display that slept or a first frame has none.
        if now.saturating_duration_since(last.read_at) > PHASE_LIFETIME
            || last.read_at.saturating_duration_since(previous.read_at) > PHASE_LIFETIME
        {
            return None;
        }
        let frames = last.stamp.sequence.wrapping_sub(previous.stamp.sequence);
        if frames == 0 || frames > 1000 || last.stamp.micros <= previous.stamp.micros {
            return None;
        }
        let measured = i128::from(last.stamp.micros - previous.stamp.micros) / i128::from(frames);
        if (measured - period).unsigned_abs() * 100
            > period.unsigned_abs() * PERIOD_TOLERANCE_PERCENT
        {
            return None;
        }
        // The vblank's own period, which a pixel clock off its nominal
        // value, or a panel's refresh-rate switching, moves from the mode's.
        let period = measured;
        let offset = self.offsets.get(..self.filled)?.iter().copied().min()?;
        let vblank = i128::from(last.stamp.micros).checked_add(offset)?;
        let now_micros = i128::try_from(now.checked_duration_since(self.base)?.as_micros()).ok()?;
        // The first vblank after now: the anchor advanced by whole periods.
        let behind = now_micros.checked_sub(vblank)?;
        let periods = behind.div_euclid(period).checked_add(1)?;
        let next = vblank.checked_add(periods.checked_mul(period)?)?;
        let at = self
            .base
            .checked_add(Duration::from_micros(u64::try_from(next).ok()?))?;
        let sequence = last
            .stamp
            .sequence
            .wrapping_add(u32::try_from(periods).ok()?);
        Some((at, sequence))
    }
}

/// The deadline the clock thread waits for, shared with the runtime that
/// sets it. A leaf mutex, never held while taking the runtime's. One per
/// process, as the KMS backend drives one CRTC: a static, so sharing it
/// allocates nothing.
pub(crate) struct ClockWake {
    deadline: Mutex<Option<Instant>>,
    changed: Condvar,
}

/// The KMS backend's wake.
pub(crate) static CLOCK_WAKE: ClockWake = ClockWake::new();

impl ClockWake {
    pub(crate) const fn new() -> ClockWake {
        ClockWake {
            deadline: Mutex::new(None),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn set(&self, deadline: Option<Instant>) {
        let mut held = self.deadline.lock().unwrap_or_else(PoisonError::into_inner);
        if *held != deadline {
            *held = deadline;
            self.changed.notify_all();
        }
    }

    /// Block until the deadline set, or `until`, whichever is first.
    pub(crate) fn wait(&self, until: Instant) {
        let mut held = self.deadline.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let target = held.map_or(until, |deadline| deadline.min(until));
            let now = Instant::now();
            let Some(left) = target
                .checked_duration_since(now)
                .filter(|left| !left.is_zero())
            else {
                return;
            };
            held = self
                .changed
                .wait_timeout(held, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The refresh period of a progressive mode, from its pixel clock and
/// totals; none for one whose vblank rate is not that simple.
pub(crate) fn mode_period(
    clock_khz: u32,
    htotal: u16,
    vtotal: u16,
    vscan: u16,
    flags: u32,
) -> Option<Duration> {
    const INTERLACE: u32 = 1 << 4;
    const DBLSCAN: u32 = 1 << 5;
    if clock_khz == 0 || flags & (INTERLACE | DBLSCAN) != 0 || vscan > 1 {
        return None;
    }
    let pixels = u64::from(htotal).checked_mul(u64::from(vtotal))?;
    let nanos = pixels.checked_mul(1_000_000)? / u64::from(clock_khz);
    (nanos > 0).then(|| Duration::from_nanos(nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_micros(16_667);

    /// A clock that saw vblanks at sequence 100 and 101, the second read
    /// at `base + 1 s` with no latency.
    fn locked(base: Instant) -> FrameClock {
        let mut clock = FrameClock::new(base);
        let stamp = 5_000_000_000u64;
        clock.observe(
            VblankStamp {
                micros: stamp - 16_667,
                sequence: 100,
            },
            base + Duration::from_secs(1) - PERIOD + Duration::from_micros(400),
        );
        clock.observe(
            VblankStamp {
                micros: stamp,
                sequence: 101,
            },
            base + Duration::from_secs(1),
        );
        clock
    }

    #[test]
    fn the_deadline_is_the_margin_before_the_next_predicted_vblank() {
        let base = Instant::now();
        let clock = locked(base);
        let vblank = base + Duration::from_secs(1);
        let margin = CURSOR_COMMIT_MARGIN;
        // Just after the vblank: the next one is a period later.
        let now = vblank + Duration::from_millis(1);
        assert_eq!(
            clock.commit_deadline(now, Some(PERIOD), margin),
            Some(vblank + PERIOD - margin)
        );
        // Three and a half periods on: still on the same phase.
        let now = vblank + PERIOD * 3 + PERIOD / 2;
        assert_eq!(
            clock.commit_deadline(now, Some(PERIOD), margin),
            Some(vblank + PERIOD * 4 - margin)
        );
        // Inside the margin: at once.
        let now = vblank + PERIOD - Duration::from_millis(1);
        assert_eq!(clock.commit_deadline(now, Some(PERIOD), margin), Some(now));
    }

    #[test]
    fn the_predicted_counter_advances_across_idle_periods_and_wraps() {
        let base = Instant::now();
        let mut clock = locked(base);
        let now = base + Duration::from_secs(1) + PERIOD * 3 + PERIOD / 2;
        assert_eq!(clock.next_vblank(now, Some(PERIOD)).unwrap().1, 105);
        clock.previous.as_mut().unwrap().stamp.sequence = u32::MAX - 3;
        clock.last.as_mut().unwrap().stamp.sequence = u32::MAX - 2;
        assert_eq!(clock.next_vblank(now, Some(PERIOD)).unwrap().1, 1);
        let mut stats = CursorStats::default();
        stats.presented(u32::MAX, 0);
        assert_eq!(stats, CursorStats::default());
        stats.presented(u32::MAX, 1);
        stats.presented(1, u32::MAX);
        stats.presented(1, 1);
        assert_eq!((stats.moves, stats.late), (3, 1));
    }

    #[test]
    fn losing_phase_forgets_both_predictions_but_keeps_saturating_counts() {
        let base = Instant::now();
        let mut clock = locked(base);
        let now = base + Duration::from_secs(1);
        clock.stage_move(now, Some(PERIOD));
        clock.queued(true);
        clock.stage_move(now, Some(PERIOD));
        assert!(clock.staged_move.is_some() && clock.queued_move.is_some());
        clock.cursor.tick(Duration::MAX);
        clock.reset();
        assert!(clock.staged_move.is_none() && clock.queued_move.is_none());
        assert_eq!(clock.cursor.max_us, u64::MAX);
        assert_eq!(clock.cursor.deadlines, [0, 0, 0, 0, 1]);
        clock.cursor.deadlines = [u64::MAX; 5];
        clock.cursor.moves = u64::MAX;
        clock.cursor.late = u64::MAX;
        let full = clock.cursor;
        clock.cursor.tick(Duration::ZERO);
        clock.cursor.presented(1, 2);
        assert_eq!(clock.cursor, full);
    }

    #[test]
    fn the_least_offset_discounts_a_late_read() {
        let base = Instant::now();
        let mut clock = locked(base);
        // Read 5 ms late: the vblank is still where the earlier offsets put it.
        clock.observe(
            VblankStamp {
                micros: 5_000_000_000 + 16_667,
                sequence: 102,
            },
            base + Duration::from_secs(1) + PERIOD + Duration::from_millis(5),
        );
        let now = base + Duration::from_secs(1) + PERIOD + Duration::from_millis(6);
        assert_eq!(
            clock.commit_deadline(now, Some(PERIOD), CURSOR_COMMIT_MARGIN),
            Some(base + Duration::from_secs(1) + PERIOD * 2 - CURSOR_COMMIT_MARGIN)
        );
    }

    #[test]
    fn no_phase_without_two_recent_counted_vblanks_on_the_modes_period() {
        let base = Instant::now();
        let now = base + Duration::from_secs(1) + Duration::from_millis(2);
        let margin = CURSOR_COMMIT_MARGIN;
        let mut clock = FrameClock::new(base);
        assert_eq!(clock.commit_deadline(now, Some(PERIOD), margin), None);
        clock.observe(
            VblankStamp {
                micros: 1,
                sequence: 7,
            },
            base,
        );
        assert_eq!(
            clock.commit_deadline(now, Some(PERIOD), margin),
            None,
            "one vblank"
        );
        // simpledrm: completions stamped at the commit, sequence zero.
        let mut fake = FrameClock::new(base);
        fake.observe(
            VblankStamp {
                micros: 1_000,
                sequence: 0,
            },
            base,
        );
        fake.observe(
            VblankStamp {
                micros: 2_000,
                sequence: 0,
            },
            base + Duration::from_millis(1),
        );
        assert_eq!(
            fake.commit_deadline(base + Duration::from_millis(2), Some(PERIOD), margin),
            None
        );
        // A period the stamps contradict.
        let clock = locked(base);
        assert_eq!(clock.commit_deadline(now, Some(PERIOD * 2), margin), None);
        assert_eq!(clock.commit_deadline(now, None, margin), None);
        // Stale.
        assert_eq!(
            clock.commit_deadline(now + Duration::from_secs(2), Some(PERIOD), margin),
            None
        );
        let mut reset = locked(base);
        reset.reset();
        assert_eq!(reset.commit_deadline(now, Some(PERIOD), margin), None);
    }

    /// Within the tolerance, the vblanks' own spacing is what is predicted
    /// with, not the mode's nominal period.
    #[test]
    fn the_stamps_period_is_predicted_with() {
        let base = Instant::now();
        let spacing = Duration::from_micros(16_800);
        let mut clock = FrameClock::new(base);
        clock.observe(
            VblankStamp {
                micros: 1_000_000,
                sequence: 9,
            },
            base,
        );
        clock.observe(
            VblankStamp {
                micros: 1_000_000 + 2 * 16_800,
                sequence: 11,
            },
            base + spacing * 2,
        );
        let now = base + spacing * 5 + Duration::from_millis(1);
        assert_eq!(
            clock.commit_deadline(now, Some(PERIOD), CURSOR_COMMIT_MARGIN),
            Some(base + spacing * 6 - CURSOR_COMMIT_MARGIN)
        );
    }

    #[test]
    fn a_mode_period_is_its_totals_over_its_clock() {
        // CEA 1920x1080@60: 148.5 MHz, 2200x1125.
        assert_eq!(
            mode_period(148_500, 2200, 1125, 0, 0),
            Some(Duration::from_nanos(16_666_666))
        );
        assert_eq!(mode_period(148_500, 2200, 1125, 0, 1 << 4), None);
        assert_eq!(mode_period(0, 2200, 1125, 0, 0), None);
        assert_eq!(mode_period(148_500, 2200, 1125, 2, 0), None);
    }

    #[test]
    fn the_wake_returns_at_its_deadline_or_its_bound() {
        let wake = ClockWake::new();
        let start = Instant::now();
        wake.set(Some(start + Duration::from_millis(5)));
        wake.wait(start + Duration::from_secs(5));
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(5) && waited < Duration::from_secs(4),
            "{waited:?}"
        );
        wake.set(None);
        let start = Instant::now();
        wake.wait(start + Duration::from_millis(5));
        assert!(start.elapsed() >= Duration::from_millis(5));
    }
}
