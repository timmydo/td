//! One client's waiting seat deliveries, between the runtime, which never
//! waits, and the client's seat worker, which may be blocked in a write for
//! as long as the write deadline.
//!
//! Movement and scrolling are added into the newest waiting report where the
//! client cannot tell the difference, so a moving pointer does not fill the
//! queue of a client that is busy for a moment. Everything else takes an
//! entry, in order, and the entry past the bound ends the client.

use crate::runtime::KeyboardDelivery;
use std::collections::VecDeque;
use std::sync::mpsc::{RecvError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// Entries one client may have waiting.
pub(crate) const MAX_WAITING: usize = 256;
/// Past this many a transient delivery, which can carry a descriptor, is
/// refused; and movement is added into a scroll report and the other way
/// round, which up to here keep their order.
pub(crate) const RELAXED_WAITING: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyboardQueueResult {
    Sent,
    Overflowed,
    Closed,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Channel {
    Open,
    /// A required delivery found the queue full. The worker drains what is
    /// waiting and then ends the client.
    Overflowed,
    Closed,
}

struct State {
    waiting: VecDeque<KeyboardDelivery>,
    channel: Channel,
    senders: usize,
}

impl State {
    fn take(&mut self) -> Option<KeyboardDelivery> {
        loop {
            let mut delivery = self.waiting.pop_front()?;
            if let KeyboardDelivery::Pointer(frame) = &mut delivery {
                if !frame.settle() {
                    continue;
                }
            }
            return Some(delivery);
        }
    }
}

struct Shared {
    state: Mutex<State>,
    arrived: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn close(&self) {
        let mut state = self.state();
        if state.channel == Channel::Open {
            state.channel = Channel::Closed;
        }
        drop(state);
        self.arrived.notify_all();
    }
}

/// Dropping every sender closes the queue, as `close` does.
pub(crate) struct SeatSender(Arc<Shared>);

impl Clone for SeatSender {
    fn clone(&self) -> SeatSender {
        self.0.state().senders += 1;
        SeatSender(Arc::clone(&self.0))
    }
}

impl Drop for SeatSender {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.senders -= 1;
        let last = state.senders == 0;
        drop(state);
        if last {
            self.0.close();
        }
    }
}

pub struct SeatReceiver(Arc<Shared>);

pub(crate) fn seat_queue() -> (SeatSender, SeatReceiver) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            waiting: VecDeque::new(),
            channel: Channel::Open,
            senders: 1,
        }),
        arrived: Condvar::new(),
    });
    (SeatSender(Arc::clone(&shared)), SeatReceiver(shared))
}

impl SeatSender {
    pub(crate) fn is_open(&self) -> bool {
        self.0.state().channel == Channel::Open
    }

    pub(crate) fn close(&self) {
        self.0.close();
    }

    /// Queue what the client must not miss. Finding the queue full ends it.
    pub(crate) fn send(&self, delivery: KeyboardDelivery) -> KeyboardQueueResult {
        self.enqueue(delivery, true)
    }

    /// Queue what may be refused without ending the client.
    pub(crate) fn send_transient(&self, delivery: KeyboardDelivery) -> KeyboardQueueResult {
        self.enqueue(delivery, false)
    }

    fn enqueue(&self, delivery: KeyboardDelivery, required: bool) -> KeyboardQueueResult {
        let mut state = self.0.state();
        match state.channel {
            Channel::Open => {}
            Channel::Overflowed => return KeyboardQueueResult::Overflowed,
            Channel::Closed => return KeyboardQueueResult::Closed,
        }
        let waiting = state.waiting.len();
        if !required && waiting >= RELAXED_WAITING {
            return KeyboardQueueResult::Overflowed;
        }
        if let (KeyboardDelivery::Pointer(frame), Some(KeyboardDelivery::Pointer(newest))) =
            (&delivery, state.waiting.back_mut())
        {
            if newest.absorb(frame, waiting > RELAXED_WAITING) {
                return KeyboardQueueResult::Sent;
            }
        }
        if waiting >= MAX_WAITING
            || crate::allocation::push_back(
                &crate::allocation::Alloc::UNLIMITED,
                &mut state.waiting,
                delivery,
            )
            .is_err()
        {
            if required {
                state.channel = Channel::Overflowed;
                self.0.arrived.notify_all();
            }
            return KeyboardQueueResult::Overflowed;
        }
        self.0.arrived.notify_all();
        KeyboardQueueResult::Sent
    }
}

impl SeatReceiver {
    /// The next delivery, waiting for one. An error once the queue is no
    /// longer open and everything that was waiting has been taken.
    pub fn recv(&self) -> Result<KeyboardDelivery, RecvError> {
        let mut state = self.0.state();
        loop {
            if let Some(delivery) = state.take() {
                return Ok(delivery);
            }
            if state.channel != Channel::Open {
                return Err(RecvError);
            }
            state = self
                .0
                .arrived
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn try_recv(&self) -> Result<KeyboardDelivery, TryRecvError> {
        let mut state = self.0.state();
        match state.take() {
            Some(delivery) => Ok(delivery),
            None if state.channel == Channel::Open => Err(TryRecvError::Empty),
            None => Err(TryRecvError::Disconnected),
        }
    }

    pub fn try_iter(&self) -> impl Iterator<Item = KeyboardDelivery> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }
}

impl Drop for SeatReceiver {
    /// Nobody is left to serve: later sends say so.
    fn drop(&mut self) {
        let mut state = self.0.state();
        if state.channel == Channel::Open {
            state.channel = Channel::Closed;
        }
        state.waiting.clear();
    }
}

#[cfg(test)]
impl SeatReceiver {
    pub fn iter(&self) -> impl Iterator<Item = KeyboardDelivery> + '_ {
        std::iter::from_fn(|| self.recv().ok())
    }

    pub fn recv_timeout(
        &self,
        wait: std::time::Duration,
    ) -> Result<KeyboardDelivery, std::sync::mpsc::RecvTimeoutError> {
        use std::sync::mpsc::RecvTimeoutError;
        let deadline = std::time::Instant::now() + wait;
        loop {
            match self.try_recv() {
                Ok(delivery) => return Ok(delivery),
                Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
                Err(TryRecvError::Empty) if std::time::Instant::now() >= deadline => {
                    return Err(RecvTimeoutError::Timeout)
                }
                Err(TryRecvError::Empty) => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::{
        AxisStep, PointerAxis, PointerButtonInput, PointerButtonState, PointerEvent, PointerTarget,
        RoutedPointerFrame,
    };
    use crate::scene::SurfaceKey;

    const ONE: SurfaceKey = SurfaceKey {
        client: 1,
        object: 1,
    };
    const TWO: SurfaceKey = SurfaceKey {
        client: 1,
        object: 2,
    };

    fn at(surface: SurfaceKey, x: i32) -> PointerTarget {
        PointerTarget { surface, x, y: 0 }
    }

    fn moved(surface: SurfaceKey, time: u32) -> PointerEvent {
        PointerEvent::Motion {
            time,
            target: at(surface, i32::try_from(time).unwrap()),
        }
    }

    fn scrolled(axis: PointerAxis, time: u32, detents: i32) -> PointerEvent {
        PointerEvent::Axis {
            surface: ONE,
            time,
            step: AxisStep::of(axis, detents),
        }
    }

    fn pressed(time: u32) -> PointerEvent {
        PointerEvent::Button {
            surface: ONE,
            input: PointerButtonInput {
                time,
                button: 272,
                state: PointerButtonState::Pressed,
            },
        }
    }

    fn report(revision: u32, events: Vec<PointerEvent>) -> KeyboardDelivery {
        KeyboardDelivery::Pointer(RoutedPointerFrame {
            revision: u64::from(revision),
            client: 1,
            events,
        })
    }

    fn taken(receiver: &SeatReceiver) -> Vec<Vec<PointerEvent>> {
        receiver
            .try_iter()
            .map(|delivery| match delivery {
                KeyboardDelivery::Pointer(frame) => frame.events,
                _ => Vec::new(),
            })
            .collect()
    }

    /// Ten thousand reports are ten seconds of a gaming mouse.
    #[test]
    fn waiting_movement_is_one_entry_at_the_newest_place() {
        let (sender, receiver) = seat_queue();
        for time in 1..=10_000 {
            assert_eq!(
                sender.send(report(time, vec![moved(ONE, time)])),
                KeyboardQueueResult::Sent
            );
        }
        let Ok(KeyboardDelivery::Pointer(frame)) = receiver.try_recv() else {
            panic!("no movement waits");
        };
        assert_eq!(frame.events, [moved(ONE, 10_000)]);
        assert_eq!(frame.revision, 10_000);
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        assert!(sender.is_open());
    }

    #[test]
    fn movement_never_passes_a_click_a_key_or_another_surface() {
        let (sender, receiver) = seat_queue();
        let enter = |surface| PointerEvent::Enter {
            target: at(surface, 0),
        };
        let reports = [
            vec![moved(ONE, 1)],
            vec![pressed(2)],
            vec![moved(ONE, 3)],
            vec![moved(ONE, 4), pressed(4)],
            vec![moved(ONE, 5)],
            vec![PointerEvent::Leave { surface: ONE }, enter(TWO)],
            vec![moved(TWO, 6)],
            vec![moved(ONE, 7)],
        ];
        for (at, events) in reports.iter().enumerate() {
            sender.send(report(u32::try_from(at).unwrap(), events.clone()));
        }
        assert_eq!(taken(&receiver), reports);

        // A key between two movements keeps its place.
        sender.send(report(1, vec![moved(ONE, 1)]));
        sender.send(KeyboardDelivery::DeleteId(9));
        sender.send(report(2, vec![moved(ONE, 2)]));
        assert_eq!(
            taken(&receiver),
            [vec![moved(ONE, 1)], vec![], vec![moved(ONE, 2)]]
        );
    }

    #[test]
    fn waiting_scrolls_sum_exactly_on_each_axis() {
        use PointerAxis::{Horizontal, Vertical};
        let (sender, receiver) = seat_queue();
        for time in 1..=1_000 {
            sender.send(report(time, vec![scrolled(Vertical, time, 1)]));
        }
        sender.send(report(
            1_001,
            vec![scrolled(Vertical, 1_001, 3), scrolled(Horizontal, 1_001, 2)],
        ));
        assert_eq!(
            taken(&receiver),
            [vec![
                scrolled(Vertical, 1_001, 1_003),
                scrolled(Horizontal, 1_001, 2)
            ]]
        );
    }

    /// A view at its end ignores the rest of a turn, so a long turn up and one
    /// notch down leave it one notch from the top, not where their sum would.
    #[test]
    fn a_wheel_that_turns_back_is_told_apart_until_the_queue_is_long() {
        let vertical = |time, detents| vec![scrolled(PointerAxis::Vertical, time, detents)];
        let (sender, receiver) = seat_queue();
        for (time, detents) in [(1, 120), (2, 120), (3, -1), (4, -1), (5, 2)] {
            sender.send(report(time, vertical(time, detents)));
        }
        assert_eq!(
            taken(&receiver),
            [vertical(2, 240), vertical(4, -2), vertical(5, 2)]
        );

        // Past `RELAXED_WAITING` turns join both ways, and one that came to
        // nothing is not told.
        for time in 1..=1_001 {
            let detents = if time % 2 == 0 { -1 } else { 1 };
            assert_eq!(
                sender.send(report(time, vertical(time, detents))),
                KeyboardQueueResult::Sent
            );
        }
        let reports = taken(&receiver);
        assert!(reports.len() <= RELAXED_WAITING + 1);
        let detents: i32 = reports
            .iter()
            .flatten()
            .map(|event| match event {
                PointerEvent::Axis { step, .. } => step.detents,
                _ => 0,
            })
            .sum();
        assert_eq!(detents, 1);
    }

    /// Up to `RELAXED_WAITING` a scroll stays where the pointer was when the
    /// wheel turned; past it the two join, so a scrolling hand cannot fill
    /// the queue either.
    #[test]
    fn movement_and_scrolling_join_only_in_a_long_queue() {
        let (sender, receiver) = seat_queue();
        for turn in 0..5_000 {
            let time = turn * 2 + 1;
            assert_eq!(
                sender.send(report(time, vec![moved(ONE, time)])),
                KeyboardQueueResult::Sent
            );
            assert_eq!(
                sender.send(report(
                    time + 1,
                    vec![scrolled(PointerAxis::Vertical, time + 1, 1)]
                )),
                KeyboardQueueResult::Sent
            );
        }
        let reports = taken(&receiver);
        assert_eq!(reports.len(), RELAXED_WAITING + 1);
        assert_eq!(reports.first().unwrap(), &[moved(ONE, 1)]);
        assert_eq!(
            reports.get(1).unwrap(),
            &[scrolled(PointerAxis::Vertical, 2, 1)]
        );
        let detents: i32 = reports
            .iter()
            .flatten()
            .map(|event| match event {
                PointerEvent::Axis { step, .. } => step.detents,
                _ => 0,
            })
            .sum();
        assert_eq!(detents, 5_000);
        assert_eq!(reports.last().unwrap().first(), Some(&moved(ONE, 9_999)));
    }

    #[test]
    fn a_full_queue_ends_a_client_only_for_what_it_must_not_miss() {
        let (sender, receiver) = seat_queue();
        for _ in 0..RELAXED_WAITING {
            assert_eq!(
                sender.send_transient(KeyboardDelivery::DeleteId(1)),
                KeyboardQueueResult::Sent
            );
        }
        assert_eq!(
            sender.send_transient(KeyboardDelivery::DeleteId(1)),
            KeyboardQueueResult::Overflowed
        );
        assert!(sender.is_open());
        for _ in RELAXED_WAITING..MAX_WAITING {
            assert_eq!(
                sender.send(KeyboardDelivery::DeleteId(1)),
                KeyboardQueueResult::Sent
            );
        }
        assert_eq!(
            sender.send(KeyboardDelivery::DeleteId(1)),
            KeyboardQueueResult::Overflowed
        );
        assert!(!sender.is_open());
        // What was waiting is still delivered, then the worker is told.
        assert_eq!(receiver.iter().count(), MAX_WAITING);
        assert!(receiver.recv().is_err());
        assert_eq!(
            sender.send(KeyboardDelivery::DeleteId(1)),
            KeyboardQueueResult::Overflowed
        );
    }

    /// Joining a waiting report is no way past the refusal.
    #[test]
    fn a_transient_move_is_refused_where_a_required_one_joins() {
        let (sender, receiver) = seat_queue();
        for _ in 1..RELAXED_WAITING {
            sender.send(KeyboardDelivery::DeleteId(1));
        }
        sender.send(report(1, vec![moved(ONE, 1)]));
        assert_eq!(
            sender.send_transient(report(2, vec![moved(ONE, 2)])),
            KeyboardQueueResult::Overflowed
        );
        assert!(sender.is_open());
        assert_eq!(
            sender.send(report(3, vec![moved(ONE, 3)])),
            KeyboardQueueResult::Sent
        );
        let reports = taken(&receiver);
        assert_eq!(reports.len(), RELAXED_WAITING);
        assert_eq!(reports.last().unwrap(), &[moved(ONE, 3)]);
    }

    #[test]
    fn either_end_leaving_is_seen_by_the_other() {
        let (sender, receiver) = seat_queue();
        let waiter = std::thread::spawn(move || receiver.recv().is_err());
        let kept = sender.clone();
        drop(kept);
        assert!(sender.is_open(), "one of two senders left");
        drop(sender);
        assert!(waiter.join().unwrap());

        let (sender, receiver) = seat_queue();
        drop(receiver);
        assert_eq!(
            sender.send(KeyboardDelivery::DeleteId(1)),
            KeyboardQueueResult::Closed
        );
    }
}
