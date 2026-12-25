//! What the display owes the scene: the paint not taken yet, the frame in
//! flight, a driver reset and display sleep. The runtime renders and talks
//! to the backend; this decides nothing about either.

use std::time::{Duration, Instant};

use crate::buffer::DamageRegion;
use crate::output::{Damage, FrameId, ResetState, Submission};

/// How many recovered frames are remembered exactly. One older than all of
/// them is still accepted as late (`evicted`), so the bound costs precision
/// about ancient frames, never a refusal of a real completion.
pub(crate) const MAX_RECOVERED_FRAMES: usize = 8;

/// Consecutive failed recoveries of one frame after which the watchdog gives
/// up and ends the process. One tick apart, though each attempt may itself
/// block for the kernel's commit timeout, so this can be tens of seconds of
/// a CRTC that refuses to be set.
pub(crate) const MAX_FAILED_RECOVERIES: u32 = 3;

/// A paint the display refused. The scene is current and the paint stays
/// owed, so this is no failure of whoever asked: `Display::owe_refused`
/// takes it. It does not turn into a `String` by `?`; a caller whose own
/// answer is that paint says so with `into_failure`.
#[derive(Debug)]
#[must_use]
pub(crate) struct PaintRefused(String);

impl PaintRefused {
    /// The refusal as the caller's own failure.
    pub(crate) fn into_failure(self) -> String {
        self.0
    }
}

impl From<String> for PaintRefused {
    fn from(error: String) -> Self {
        Self(error)
    }
}

/// The one frame a backend has queued and not yet reported on glass, and the
/// paint that rendered it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InFlight {
    pub(crate) frame: FrameId,
    pub(crate) since: Instant,
    pub(crate) epoch: u64,
}

/// What a completion the backend reported answers.
#[derive(Debug)]
pub(crate) enum Completion {
    InFlight(InFlight),
    /// A frame the watchdog already put on glass.
    Late,
    Unknown,
}

pub(crate) struct Display {
    /// The scene has changed since the last paint taken.
    owed: bool,
    /// What the next paint will tell the backend about what changed. The
    /// backend discovers ordinary damage itself, so this carries only the
    /// case it cannot: pixels the compositor did not write and its shadow
    /// copy therefore cannot see.
    damage: Damage,
    /// What the retained frame lacks: `None` when it may differ anywhere
    /// from the scene, which every request but a refilled client commit
    /// says; otherwise only the output damage refilled commits named since
    /// the last successful paint. A paint may then redraw just that.
    clip: Option<DamageRegion>,
    /// The latest requested paint's answer, or None before a paint, while
    /// pending, or after failure. No `Presented` default, so observing
    /// `Presented` proves a paint answered it, which a default would make
    /// unfalsifiable: fbdev has no other answer to give. A `Queued(frame)`
    /// answer becomes `Presented` when that frame's completion arrives and
    /// no later request has replaced it.
    answer: Option<Submission>,
    /// Whether the last attempt at an owed paint was refused, so a paint
    /// that keeps being refused is reported once rather than every tick.
    refusing: bool,
    /// A backend that answers `Queued` takes one frame at a time: while this
    /// is set a repaint is OWED rather than taken, and the completion that
    /// clears it takes the owed one. That is what coalesces a burst of
    /// commits into one frame per vblank instead of a queue of stale ones.
    in_flight: Option<InFlight>,
    /// Frames the watchdog put on glass by modeset, whose completions may
    /// still arrive. Only these are accepted late: the kernel sends one
    /// completion per flip, so any other that is not the frame in flight is
    /// one the runtime cannot place. Oldest first, without gaps.
    recovered: [Option<FrameId>; MAX_RECOVERED_FRAMES],
    /// The newest recovered frame forgotten to keep `recovered` bounded. A
    /// completion at or below it is late beyond memory, not unknown: a
    /// guest paused across many stalls delivers exactly that burst.
    evicted: Option<FrameId>,
    /// Consecutive failed recoveries of the frame in flight.
    failed_recoveries: u32,
    /// Hold new submissions until the driver's reset has finished.
    resetting: bool,
    /// Display sleep (td-compositor/DESIGN.md, "Display sleep"): the
    /// backend's idle limit, `None` for never.
    idle: Option<Duration>,
    last_input: Instant,
    /// The attention menu's `D`, taken once its screen has closed.
    sleep_requested: bool,
    /// The backend turned the display off; every paint is owed until input
    /// wakes it.
    asleep: bool,
    /// Input requested a wake but no frame has reached glass yet.
    waking: bool,
}

impl Display {
    pub(crate) fn new(idle: Option<Duration>, now: Instant) -> Self {
        Self {
            owed: false,
            damage: Damage::Unknown,
            clip: None,
            answer: None,
            refusing: false,
            in_flight: None,
            recovered: [None; MAX_RECOVERED_FRAMES],
            evicted: None,
            failed_recoveries: 0,
            resetting: false,
            idle,
            last_input: now,
            sleep_requested: false,
            asleep: false,
            waking: false,
        }
    }

    /// Whether a paint is owed.
    pub(crate) fn owes(&self) -> bool {
        self.owed
    }

    /// Whether the latest paint asked for is on glass and none is owed.
    pub(crate) fn settled(&self) -> bool {
        !self.owed && self.answer == Some(Submission::Presented)
    }

    /// Whether the last paint was taken as asked and nothing was asked since,
    /// so a paint of the bar alone may follow it.
    pub(crate) fn up_to_date(&self) -> bool {
        self.damage == Damage::Unknown && self.answer.is_some() && !self.owed
    }

    #[cfg(test)]
    pub(crate) fn answer(&self) -> Option<Submission> {
        self.answer
    }

    pub(crate) fn damage(&self) -> Damage {
        self.damage
    }

    /// The next paint tells the backend everything changed.
    pub(crate) fn damage_all(&mut self) {
        self.damage = Damage::Whole;
    }

    pub(crate) fn clip(&self) -> Option<DamageRegion> {
        self.clip
    }

    pub(crate) fn clip_mut(&mut self) -> Option<&mut DamageRegion> {
        self.clip.as_mut()
    }

    /// The retained frame may differ from the scene anywhere.
    pub(crate) fn unclip(&mut self) {
        self.clip = None;
    }

    /// A paint is being asked for: no earlier answer stands for it.
    pub(crate) fn unanswer(&mut self) {
        self.answer = None;
    }

    pub(crate) fn owe(&mut self) {
        self.owed = true;
    }

    /// The backend took the paint of `epoch`.
    pub(crate) fn taken(&mut self, submission: Submission, epoch: u64) {
        if let Submission::Queued(frame) = submission {
            self.fly(frame, epoch);
        }
        self.answer = Some(submission);
        self.clip = Some(DamageRegion::default());
        self.damage = Damage::Unknown;
        self.owed = false;
    }

    /// Report a paint the display refuses when that starts and when it
    /// stops, however many paints are refused between.
    pub(crate) fn owe_refused(&mut self, painted: Result<(), PaintRefused>) {
        match painted {
            Err(PaintRefused(error)) if !self.refusing => {
                self.refusing = true;
                eprintln!("td-compositor: owed paint failing: {error}");
            }
            Err(_) => {}
            Ok(()) if self.refusing && !self.owed => {
                self.refusing = false;
                eprintln!("td-compositor: owed paint taken");
            }
            Ok(()) => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn refusing(&self) -> bool {
        self.refusing
    }

    pub(crate) fn in_flight(&self) -> Option<InFlight> {
        self.in_flight
    }

    /// The backend queued `frame`, which shows the paint of `epoch`.
    pub(crate) fn fly(&mut self, frame: FrameId, epoch: u64) {
        self.in_flight = Some(InFlight {
            frame,
            since: Instant::now(),
            epoch,
        });
    }

    /// Whether a frame in flight or a driver reset holds the next paint.
    pub(crate) fn busy(&self) -> bool {
        self.in_flight.is_some() || self.resetting
    }

    /// Whether the backend can take nothing now, not even a cursor change.
    pub(crate) fn held(&self) -> bool {
        self.busy() || self.asleep
    }

    /// Place a completion. A recovered frame's is forgotten once seen.
    pub(crate) fn completion(&mut self, frame: FrameId) -> Completion {
        if let Some(in_flight) = self.in_flight.filter(|flying| flying.frame == frame) {
            return Completion::InFlight(in_flight);
        }
        let mut known = self.recovered.iter();
        if let Some(at) = known.position(|seen| *seen == Some(frame)) {
            if let Some(tail) = self.recovered.get_mut(at..) {
                tail.rotate_left(1);
                if let Some(last) = tail.last_mut() {
                    *last = None;
                }
            }
            return Completion::Late;
        }
        if self.evicted.is_some_and(|evicted| frame <= evicted) {
            return Completion::Late;
        }
        Completion::Unknown
    }

    /// The frame in flight reached the screen.
    pub(crate) fn landed(&mut self) {
        self.in_flight = None;
        self.failed_recoveries = 0;
    }

    /// The watchdog put `frame` on glass; its completion may still come.
    pub(crate) fn recovered(&mut self, frame: FrameId) {
        self.landed();
        if let Some(free) = self.recovered.iter_mut().find(|slot| slot.is_none()) {
            *free = Some(frame);
            return;
        }
        self.recovered.rotate_left(1);
        if let Some(last) = self.recovered.last_mut() {
            self.evicted = *last;
            *last = Some(frame);
        }
    }

    /// How many recoveries of the frame in flight have now failed in a row.
    pub(crate) fn recovery_failed(&mut self) -> u32 {
        self.failed_recoveries = self.failed_recoveries.saturating_add(1);
        self.failed_recoveries
    }

    #[cfg(test)]
    pub(crate) fn failed_recoveries(&mut self) -> &mut u32 {
        &mut self.failed_recoveries
    }

    /// `frame` is on glass: if it is still the latest paint's answer, that
    /// answer becomes `Presented`.
    pub(crate) fn shown(&mut self, frame: FrameId) {
        if self.answer == Some(Submission::Queued(frame)) {
            self.answer = Some(Submission::Presented);
        }
    }

    pub(crate) fn resetting(&self) -> bool {
        self.resetting
    }

    /// Follow the driver's reset; whether one starts here.
    pub(crate) fn follow_reset(&mut self, state: ResetState) -> bool {
        let starts = state != ResetState::Clear && !self.resetting;
        self.resetting = state == ResetState::InProgress;
        starts
    }

    pub(crate) fn asleep(&self) -> bool {
        self.asleep
    }

    pub(crate) fn waking(&self) -> bool {
        self.waking
    }

    /// Lit, and not asked to be anything else.
    pub(crate) fn stays_lit(&self) -> bool {
        !(self.asleep || self.waking || self.sleep_requested)
    }

    #[cfg(test)]
    pub(crate) fn set_idle(&mut self, idle: Option<Duration>) {
        self.idle = idle;
    }

    pub(crate) fn restart_idle(&mut self, now: Instant) {
        self.last_input = now;
    }

    pub(crate) fn request_sleep(&mut self) {
        self.sleep_requested = true;
    }

    pub(crate) fn withdraw_sleep(&mut self) {
        self.sleep_requested = false;
    }

    /// Whether the display may turn off now, asked to or idle long enough.
    pub(crate) fn sleep_due(&self, now: Instant) -> bool {
        let idle = self
            .idle
            .is_some_and(|limit| now.saturating_duration_since(self.last_input) >= limit);
        !self.held() && !self.waking && (self.sleep_requested || idle)
    }

    pub(crate) fn slept(&mut self, asleep: bool) {
        self.asleep = asleep;
    }

    /// Owe a sleeping display the paint that lights it, answering whether it
    /// was asleep. The whole scene: the wake is what may begin a
    /// pointer-free run.
    pub(crate) fn wake(&mut self) -> bool {
        if !self.asleep {
            return false;
        }
        self.asleep = false;
        self.waking = true;
        self.owed = true;
        self.clip = None;
        true
    }

    /// A frame is on glass, so a wake is over.
    pub(crate) fn lit(&mut self) {
        self.waking = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(at: u64) -> FrameId {
        FrameId::from_cookie(at)
    }

    #[test]
    fn a_refused_paint_stays_owed_until_one_is_taken() {
        let mut display = Display::new(None, Instant::now());
        assert!(!display.owes() && !display.settled() && !display.up_to_date());
        display.unanswer();
        display.owe();
        display.owe_refused(Err(PaintRefused(String::new())));
        assert!(display.owes() && display.refusing());
        // Another paint's success is not this one's.
        display.owe_refused(Ok(()));
        assert!(display.refusing());

        display.taken(Submission::Queued(frame(1)), 1);
        display.owe_refused(Ok(()));
        assert!(!display.owes() && !display.refusing());
        assert!(display.up_to_date() && !display.settled() && display.busy());
        display.landed();
        display.shown(frame(1));
        assert!(display.settled() && !display.busy());
    }

    #[test]
    fn a_completion_is_the_frame_in_flight_a_recovered_one_or_unknown() {
        let mut display = Display::new(None, Instant::now());
        let last = MAX_RECOVERED_FRAMES as u64 + 2;
        for at in 1..=last {
            display.taken(Submission::Queued(frame(at)), at);
            assert!(matches!(
                display.completion(frame(at)),
                Completion::InFlight(flying) if flying.epoch == at
            ));
            assert_eq!(display.recovery_failed(), 1);
            display.recovered(frame(at));
        }
        // Remembered once, and forgotten ones are late rather than unknown.
        assert!(matches!(display.completion(frame(last)), Completion::Late));
        assert!(matches!(
            display.completion(frame(last)),
            Completion::Unknown
        ));
        for _ in 0..2 {
            assert!(matches!(display.completion(frame(1)), Completion::Late));
        }
        assert!(matches!(
            display.completion(frame(last + 1)),
            Completion::Unknown
        ));
    }

    #[test]
    fn a_display_sleeps_when_idle_or_asked_and_wakes_owing_a_paint() {
        let start = Instant::now();
        let limit = Duration::from_secs(60);
        let mut display = Display::new(Some(limit), start);
        assert!(!display.sleep_due(start));
        assert!(display.sleep_due(start + limit));
        display.restart_idle(start + limit);
        assert!(!display.sleep_due(start + limit));
        display.request_sleep();
        assert!(display.sleep_due(start + limit) && !display.stays_lit());
        assert!(display.follow_reset(ResetState::InProgress));
        assert!(!display.follow_reset(ResetState::InProgress));
        assert!(!display.sleep_due(start + limit), "a reset is running");
        assert!(!display.follow_reset(ResetState::Clear));

        assert!(!display.wake(), "not asleep yet");
        display.withdraw_sleep();
        display.slept(true);
        assert!(display.held() && !display.owes());
        assert!(display.wake());
        assert!(display.waking() && display.owes() && !display.held());
        display.lit();
        assert!(display.stays_lit());
    }
}
