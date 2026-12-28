//! Places for DATA, as the storage worker gives them. The worker takes the
//! lock of no slot but the one it serves: the network and a verifier hold
//! theirs while they wait. What it has to know of the others is in their
//! cells, and only the network ends a sender, whose slot it owns.
use super::{wait::Cell, Tick};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// What a slot does with a place.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Place {
    /// It has none, or its message is complete.
    Kept,
    /// The worker is about to get it back.
    Left,
    /// It sends, and keeps up until this microsecond at least.
    Sends(u64),
}
const KEPT: u64 = u64::MAX;
const LEFT: u64 = u64::MAX - 1;

const QUIET: u8 = 0;
const ASKED: u8 = 1;
const DECLINED: u8 = 2;

/// The part of a cell that needs no lock.
pub(super) struct Sender {
    place: AtomicU64,
    /// Whether the worker wants this sender ended, and what became of it.
    end: AtomicU8,
}
impl Sender {
    pub(super) const fn new() -> Self {
        Self {
            place: AtomicU64::new(KEPT),
            end: AtomicU8::new(QUIET),
        }
    }
    pub(super) fn publish(&self, place: Place) {
        let place = match place {
            Place::Kept => KEPT,
            Place::Left => LEFT,
            Place::Sends(until) => until.min(LEFT - 1),
        };
        self.place.store(place, Ordering::Release);
    }
    fn place(&self) -> Place {
        match self.place.load(Ordering::Acquire) {
            KEPT => Place::Kept,
            LEFT => Place::Left,
            until => Place::Sends(until),
        }
    }
    /// For the network: whether to end this sender, which is `late` or not.
    pub(super) fn ends(&self, late: bool) -> bool {
        let next = if late { QUIET } else { DECLINED };
        let asked = self
            .end
            .compare_exchange(ASKED, next, Ordering::AcqRel, Ordering::Acquire);
        asked.is_ok() && late
    }
}

/// The worker's own account. One that waits is served at a time.
pub(super) struct Room<'a, T> {
    cells: &'a [Cell<T>],
    /// The slot that the worker serves.
    at: usize,
    /// Whom the network is to end.
    asked: Option<usize>,
    /// For whom. Once the place is there, nobody else gets it.
    owed: Option<usize>,
}
impl<'a, T> Room<'a, T> {
    pub(super) fn new(cells: &'a [Cell<T>]) -> Self {
        Self {
            cells,
            at: 0,
            asked: None,
            owed: None,
        }
    }
    pub(super) fn serve(&mut self, at: usize) {
        self.at = at;
    }
    fn sender(&self, at: usize) -> Option<&'a Sender> {
        self.cells.get(at).map(|cell| &cell.sender)
    }
    fn withdraw(&mut self) {
        if let Some(sender) = self.asked.take().and_then(|at| self.sender(at)) {
            sender.end.store(QUIET, Ordering::Release);
        }
        self.owed = None;
    }

    /// Whether a place that is free now belongs to another one.
    pub(super) fn reserved(&self) -> bool {
        self.asked.is_none() && self.owed.is_some_and(|owed| owed != self.at)
    }

    /// The served one found no place. Ask the network to end the sender that
    /// is furthest behind, unless a place is about to be free. `ended` is the
    /// slot's: whether somebody was ended for this wait already.
    pub(super) fn ask(&mut self, now: Tick, ended: &mut bool) {
        if let Some(owed) = self.owed {
            if owed != self.at {
                return;
            }
            let Some(sender) = self.asked.and_then(|at| self.sender(at)) else {
                // Its place came, and was not enough.
                self.owed = None;
                return;
            };
            match sender.end.load(Ordering::Acquire) {
                QUIET => return,
                ASKED if sender.place() != Place::Kept => return,
                // It caught up, or its message is complete.
                _ => (),
            }
            self.withdraw();
            *ended = false;
        }
        if *ended {
            return;
        }
        let now = now.0.saturating_mul(1000);
        let mut slowest = None;
        for (at, cell) in self.cells.iter().enumerate() {
            match cell.sender.place() {
                Place::Left => return,
                Place::Sends(until) if until <= now => {
                    if slowest.is_none_or(|(first, _)| until < first) {
                        slowest = Some((until, at));
                    }
                }
                Place::Sends(_) | Place::Kept => (),
            }
        }
        let Some((_, at)) = slowest else {
            return;
        };
        let Some(sender) = self.sender(at) else {
            return;
        };
        sender.end.store(ASKED, Ordering::Release);
        self.asked = Some(at);
        self.owed = Some(self.at);
        *ended = true;
    }

    /// The worker is done with the served slot, which it `retired`, or which
    /// still `waits` for a place.
    pub(super) fn served(&mut self, retired: bool, waits: bool) {
        if self.asked == Some(self.at) {
            if let Some(sender) = self.sender(self.at) {
                sender.end.store(QUIET, Ordering::Release);
            }
            self.asked = None;
            if !retired {
                self.owed = None;
            }
        }
        if self.owed == Some(self.at) && !waits {
            self.withdraw();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const NOW: Tick = Tick(20_000);

    fn cells<const N: usize>(places: [Place; N]) -> [Cell<()>; N] {
        places.map(|place| {
            let cell = Cell::new(());
            cell.sender.publish(place);
            cell
        })
    }
    fn ask<T>(room: &mut Room<'_, T>, at: usize, ended: &mut bool) {
        room.serve(at);
        assert!(!room.reserved());
        room.ask(NOW, ended);
        room.served(false, true);
    }
    fn asked<T>(cells: &[Cell<T>]) -> Vec<usize> {
        let asked = |cell: &Cell<T>| cell.sender.end.load(Ordering::SeqCst) == ASKED;
        (0..cells.len()).filter(|at| asked(&cells[*at])).collect()
    }

    /// The network sleeps with the locks of its slots, and a verifier waits
    /// for DNS with one.
    #[test]
    fn the_worker_waits_for_no_other_slot() {
        let (done, over) = std::sync::mpsc::channel();
        let sends = [3, 1, 2].map(Place::Sends);
        let cells = std::sync::Arc::new(cells(sends));
        let held: Vec<_> = cells.iter().map(|cell| cell.slot.lock().unwrap()).collect();
        let worker = cells.clone();
        std::thread::spawn(move || {
            let (mut room, mut ended) = (Room::new(&worker[..]), false);
            ask(&mut room, 0, &mut ended);
            assert!(ended);
            room.serve(1);
            room.served(true, false);
            room.serve(2);
            assert!(room.reserved());
            done.send(asked(&worker[..])).unwrap();
        });
        let asked = over.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(asked, Ok(vec![]));
        drop(held);
    }

    #[test]
    fn one_that_waits_gets_the_place_of_the_slowest() {
        let [slow, slower] = [2, 1].map(Place::Sends);
        let cells = cells([Place::Kept, Place::Kept, slow, slower]);
        let (mut room, mut first, mut second) = (Room::new(&cells), false, false);
        ask(&mut room, 0, &mut first);
        assert_eq!((asked(&cells), first), (vec![3], true));
        // Neither a second one nor a second time.
        ask(&mut room, 1, &mut second);
        ask(&mut room, 0, &mut first);
        assert_eq!((asked(&cells), second), (vec![3], false));

        assert!(cells[3].sender.ends(true));
        cells[3].sender.publish(Place::Left);
        ask(&mut room, 0, &mut first);
        room.serve(3);
        cells[3].sender.publish(Place::Kept);
        room.served(true, false);
        room.serve(1);
        assert!(room.reserved());
        room.ask(NOW, &mut second);
        room.served(false, true);
        assert!(asked(&cells).is_empty());
        room.serve(0);
        assert!(!room.reserved());
        room.served(false, false);
        // Now it is the turn of the second.
        ask(&mut room, 1, &mut second);
        assert_eq!((asked(&cells), second), (vec![2], true));
    }

    #[test]
    fn nobody_is_ended_who_keeps_up_or_while_a_place_becomes_free() {
        let late = Place::Sends(1);
        for other in [Place::Left, Place::Kept, Place::Sends(20_000_001)] {
            let cells = cells([Place::Kept, late, other]);
            let (mut room, mut ended) = (Room::new(&cells), false);
            ask(&mut room, 0, &mut ended);
            assert_eq!(ended, other != Place::Left, "{other:?}");
        }
        let cells = cells([Place::Kept, Place::Sends(20_000_001), late]);
        let (mut room, mut ended) = (Room::new(&cells), false);
        ask(&mut room, 0, &mut ended);
        // It caught up after all, and then the other one is late.
        assert!(!cells[2].sender.ends(false));
        cells[2].sender.publish(Place::Sends(20_000_001));
        cells[1].sender.publish(late);
        ask(&mut room, 0, &mut ended);
        assert_eq!(asked(&cells), [1]);
        // This one's message became complete.
        cells[1].sender.publish(Place::Kept);
        cells[2].sender.publish(late);
        ask(&mut room, 0, &mut ended);
        assert_eq!(asked(&cells), [2]);
        // And nobody waits any more.
        room.serve(0);
        room.served(true, false);
        assert!(!cells[2].sender.ends(true));
        assert!(asked(&cells).is_empty());
    }

    #[test]
    fn a_place_that_was_not_enough_ends_nobody_else() {
        let cells = cells([Place::Kept, Place::Sends(1), Place::Sends(2)]);
        let (mut room, mut ended) = (Room::new(&cells), false);
        ask(&mut room, 0, &mut ended);
        assert!(cells[1].sender.ends(true));
        cells[1].sender.publish(Place::Kept);
        room.serve(1);
        room.served(true, false);
        for _ in 0..2 {
            ask(&mut room, 0, &mut ended);
            assert!(asked(&cells).is_empty() && ended);
        }
    }
}
