//! Places for DATA, as the storage worker gives them. The worker takes the
//! lock of no slot but the one it serves: the network and a verifier hold
//! theirs while they wait. What it has to know of the others is in their
//! cells, and only the network ends a sender, whose slot it owns.
//!
//! One that waits has a turn from the moment in which it asks for a sender's
//! end. The turn is over when that sender keeps its place, or when the one
//! that waits has tried once after the place came. So a free place is kept
//! from the others for one try at most.
use super::{wait::Cell, Tick};
use crate::limits::MAX_SMTP_SESSIONS;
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

/// The worker wants nothing of this sender.
const QUIET: u8 = 0;
/// The worker wants it ended. Only the network goes on from here.
const ASKED: u8 = 1;
/// It kept up, or its message is complete.
const DECLINED: u8 = 2;
const ENDED: u8 = 3;

/// The part of a cell that needs no lock.
pub(super) struct Sender {
    place: AtomicU64,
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
        let answer = if late { ENDED } else { DECLINED };
        let asked = self
            .end
            .compare_exchange(ASKED, answer, Ordering::AcqRel, Ordering::Acquire);
        asked.is_ok() && late
    }
    /// Whether its place may still come: the network has not answered, or
    /// ended it. A request that came after its message was complete is not
    /// answered, but its place tells.
    fn may_end(&self) -> bool {
        match self.end.load(Ordering::Acquire) {
            ENDED => true,
            ASKED => self.place() != Place::Kept,
            _ => false,
        }
    }
    /// Take the request back, and say whether the network ended it.
    fn settle(&self) -> bool {
        self.end.swap(QUIET, Ordering::AcqRel) == ENDED
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Turn {
    /// The slot that waits.
    waits: usize,
    /// Whom the network is to end for it, until that one's place came.
    asked: Option<usize>,
}

/// The worker's own account.
pub(super) struct Room<'a, T> {
    cells: &'a [Cell<T>],
    /// The slot that the worker serves.
    at: usize,
    turn: Option<Turn>,
    /// For which slots a sender was ended while they wait.
    ended: [bool; MAX_SMTP_SESSIONS],
}
impl<'a, T> Room<'a, T> {
    pub(super) fn new(cells: &'a [Cell<T>]) -> Self {
        Self {
            cells,
            at: 0,
            turn: None,
            ended: [false; MAX_SMTP_SESSIONS],
        }
    }
    pub(super) fn serve(&mut self, at: usize) {
        self.at = at;
    }
    fn sender(&self, at: usize) -> Option<&'a Sender> {
        self.cells.get(at).map(|cell| &cell.sender)
    }
    fn mark(&mut self, at: usize, ended: bool) {
        if let Some(mark) = self.ended.get_mut(at) {
            *mark = ended;
        }
    }
    fn settle(&mut self, turn: Turn) {
        if let Some(sender) = turn.asked.and_then(|at| self.sender(at)) {
            if sender.settle() {
                self.mark(turn.waits, true);
            }
        }
    }
    /// End the turn, if it is the served one's.
    fn pass(&mut self) {
        if let Some(turn) = self.turn.take_if(|turn| turn.waits == self.at) {
            self.settle(turn);
        }
    }

    /// Whether the place that is free is kept for another one's try.
    pub(super) fn reserved(&self) -> bool {
        self.turn
            .is_some_and(|turn| turn.asked.is_none() && turn.waits != self.at)
    }

    /// The served one tried to get a place. If all were `taken`, have the
    /// network end the sender that is furthest behind.
    pub(super) fn tried(&mut self, taken: bool, now: Tick) {
        if !taken {
            self.pass();
        } else if let Some(sender) = self.choose(now) {
            self.ask(sender);
        }
    }
    /// Whom to end for the served one: nobody during a turn, a second time,
    /// or while a place is about to be free.
    fn choose(&mut self, now: Tick) -> Option<usize> {
        if let Some(turn) = self.turn {
            let sender = turn.asked.and_then(|at| self.sender(at));
            if turn.waits != self.at || sender.is_some_and(Sender::may_end) {
                return None;
            }
            self.pass();
        }
        if self.ended.get(self.at).is_none_or(|ended| *ended) {
            return None;
        }
        let now = now.0.saturating_mul(1000);
        let mut slowest = None;
        for (at, cell) in self.cells.iter().enumerate() {
            match cell.sender.place() {
                Place::Left => return None,
                Place::Sends(until) if until <= now => {
                    if slowest.is_none_or(|(first, _)| until < first) {
                        slowest = Some((until, at));
                    }
                }
                Place::Sends(_) | Place::Kept => (),
            }
        }
        slowest.map(|(_, at)| at)
    }
    fn ask(&mut self, at: usize) {
        if let Some(sender) = self.sender(at) {
            sender.end.store(ASKED, Ordering::Release);
            self.turn = Some(Turn {
                waits: self.at,
                asked: Some(at),
            });
        }
    }

    /// The worker is done with the served slot, which it `retired`, or which
    /// still `waits` for a place.
    pub(super) fn served(&mut self, retired: bool, waits: bool) {
        if let Some(turn) = self.turn.take_if(|turn| turn.asked == Some(self.at)) {
            self.settle(turn);
            self.turn = retired.then_some(Turn {
                asked: None,
                ..turn
            });
        }
        if !waits {
            self.pass();
            self.mark(self.at, false);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const NOW: Tick = Tick(20_000);

    fn cells<const N: usize>(places: [Place; N]) -> [Cell<()>; N] {
        places.map(|place| {
            let cell = Cell::new(());
            cell.sender.publish(place);
            cell
        })
    }

    /// The network sleeps with the locks of its slots, and a verifier waits
    /// for DNS with one.
    #[test]
    fn the_worker_waits_for_no_other_slot() {
        let (done, over) = std::sync::mpsc::channel();
        let cells = std::sync::Arc::new(cells([Place::Kept, Place::Sends(2), Place::Sends(1)]));
        let held: Vec<_> = cells.iter().map(|cell| cell.slot.lock().unwrap()).collect();
        let worker = cells.clone();
        std::thread::spawn(move || {
            let mut room = Room::new(&worker[..]);
            room.serve(0);
            room.tried(true, NOW);
            room.served(false, true);
            // The one that is furthest behind.
            done.send(room.turn.unwrap().asked).unwrap();
            room.serve(2);
            room.served(true, false);
            room.serve(1);
            done.send(room.reserved().then_some(0)).unwrap();
        });
        let wait = std::time::Duration::from_secs(10);
        assert_eq!(over.recv_timeout(wait), Ok(Some(2)));
        assert_eq!(over.recv_timeout(wait), Ok(Some(0)));
        drop(held);
    }

    /// What a slot of the walk does.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum Does {
        Nothing,
        Waits,
        Sends,
        /// It sends and is behind.
        Lags,
        /// Its message is complete, and the worker has yet to file it.
        Complete,
        /// The worker has yet to take its place back.
        Leaves,
    }
    use Does::*;

    const SLOTS: usize = 4;
    /// Two connections of one peer, which gets one of the two places at most.
    const PEERS: [u8; SLOTS] = [0, 0, 1, 2];
    const PLACES: usize = 2;

    /// All that the next step depends on.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    struct World {
        does: [Does; SLOTS],
        /// Whether the network has published what the slot does.
        told: [bool; SLOTS],
        place: [u64; SLOTS],
        end: [u8; SLOTS],
        turn: Option<Turn>,
        ended: [bool; SLOTS],
        /// The worker chose a sender for a slot and has yet to ask for its end.
        asking: Option<(usize, usize)>,
        /// How many were ended for a slot since it waits.
        count: [u8; SLOTS],
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        /// The network publishes what a slot does now.
        Tell(usize),
        /// Time passes: a sender falls behind.
        Lag(usize),
        /// The network's turn with a slot, in which nothing came of it.
        Look(usize),
        /// The network's turn, after which the slot does this.
        Acts(usize, Does),
        /// The worker tries for a place, and the store may be busy.
        Try(usize, bool),
        /// It asks for the end of the sender that it chose.
        Ask,
        /// It gives up a slot that waits, which it retires or not.
        Refuse(usize, bool),
        /// It files a message, or finds the store busy.
        File(usize, bool),
        Retire(usize),
    }
    use Step::*;

    impl World {
        fn new() -> Self {
            Self {
                does: [Nothing; SLOTS],
                told: [true; SLOTS],
                place: [KEPT; SLOTS],
                end: [QUIET; SLOTS],
                turn: None,
                ended: [false; SLOTS],
                asking: None,
                count: [0; SLOTS],
            }
        }
        fn holds(&self, at: usize) -> bool {
            !matches!(self.does[at], Nothing | Waits)
        }
        fn free(&self) -> bool {
            (0..SLOTS).filter(|at| self.holds(*at)).count() < PLACES
        }
        fn limited(&self, at: usize) -> bool {
            (0..SLOTS).any(|other| self.holds(other) && PEERS[other] == PEERS[at])
        }
        fn published(&self, does: Does) -> bool {
            (0..SLOTS).any(|at| self.told[at] && self.does[at] == does)
        }
        fn place_of(&self, at: usize) -> Place {
            match self.does[at] {
                Nothing | Waits | Complete => Place::Kept,
                Leaves => Place::Left,
                Sends => Place::Sends(u64::MAX / 2),
                Lags => Place::Sends(1 + at as u64),
            }
        }
        fn steps(&self) -> Vec<Step> {
            let mut steps = Vec::new();
            for at in 0..SLOTS {
                if !self.told[at] {
                    steps.push(Tell(at));
                    continue;
                }
                match self.does[at] {
                    Nothing => steps.extend([Look(at), Acts(at, Waits)]),
                    Waits => steps.push(Look(at)),
                    Sends | Lags => {
                        steps.extend([Sends, Complete, Leaves, Nothing].map(|does| Acts(at, does)));
                        let lags = self.does[at] == Lags;
                        steps.push(if lags { Look(at) } else { Lag(at) });
                    }
                    Complete | Leaves => (),
                }
                // The worker does one thing after the other.
                if self.asking.is_none() {
                    match self.does[at] {
                        Waits => steps.extend([
                            Try(at, false),
                            Try(at, true),
                            Refuse(at, false),
                            Refuse(at, true),
                        ]),
                        Complete => steps.extend([File(at, false), File(at, true)]),
                        Leaves => steps.push(Retire(at)),
                        _ => (),
                    }
                }
            }
            steps.extend(self.asking.map(|_| Ask));
            steps
        }

        fn after(mut self, step: Step) -> Self {
            let cells = [(); SLOTS].map(Cell::new);
            for (at, cell) in cells.iter().enumerate() {
                cell.sender.place.store(self.place[at], Ordering::SeqCst);
                cell.sender.end.store(self.end[at], Ordering::SeqCst);
            }
            let mut room = Room::new(&cells);
            room.turn = self.turn;
            room.ended[..SLOTS].copy_from_slice(&self.ended);
            match step {
                Tell(at) => {
                    self.told[at] = true;
                    cells[at].sender.publish(self.place_of(at));
                }
                Lag(at) => {
                    self.does[at] = Lags;
                    cells[at].sender.publish(self.place_of(at));
                }
                Look(at) => {
                    if cells[at].sender.ends(self.does[at] == Lags) {
                        let turn = self.turn.unwrap();
                        assert_eq!(turn.asked, Some(at));
                        self.count[turn.waits] += 1;
                        (self.does[at], self.told[at]) = (Leaves, false);
                    }
                }
                Acts(at, does) => {
                    assert!(!cells[at].sender.ends(false));
                    (self.does[at], self.told[at]) = (does, false);
                }
                Try(at, busy) => {
                    room.serve(at);
                    let kept = room.reserved();
                    let (free, limited) = (self.free(), self.limited(at));
                    let taken = kept || !(busy || limited || free);
                    if !taken && !busy && !limited {
                        self.does[at] = Sends;
                    }
                    let own = self.turn.is_none_or(|turn| turn.waits == at);
                    if taken {
                        self.asking = room.choose(NOW).map(|sender| (at, sender));
                    } else {
                        room.tried(false, NOW);
                        // It takes a place, or could not take a free one.
                        assert!(room.turn.is_none_or(|turn| turn.waits != at));
                    }
                    // A free place is kept for one try of one that waits.
                    let turn = room.turn;
                    assert!(!turn.is_some_and(|turn| turn.waits == at && turn.asked.is_none()));
                    // And a request does not outlast a try if nobody answers it.
                    if let Some(sender) = turn.filter(|t| t.waits == at).and_then(|t| t.asked) {
                        let answers =
                            !self.told[sender] || matches!(self.does[sender], Lags | Sends);
                        assert!(answers || self.does[sender] == Leaves);
                    }
                    // If a sender lags, one that waits has it ended.
                    let due = taken && own && self.count[at] == 0;
                    if due && self.published(Lags) && !self.published(Leaves) {
                        assert!(self.asking.is_some() || room.turn.is_some());
                    }
                    if self.asking.is_none() {
                        room.served(false, self.does[at] == Waits);
                    }
                    cells[at].sender.publish(self.place_of(at));
                }
                Ask => {
                    let (at, sender) = self.asking.take().unwrap();
                    room.serve(at);
                    room.ask(sender);
                    room.served(false, true);
                }
                Refuse(at, retired) => {
                    self.does[at] = Nothing;
                    room.serve(at);
                    room.served(retired, false);
                }
                File(at, busy) => {
                    if !busy {
                        self.does[at] = Nothing;
                    }
                    room.serve(at);
                    room.served(false, false);
                }
                Retire(at) => {
                    self.does[at] = Nothing;
                    room.serve(at);
                    room.served(true, false);
                    cells[at].sender.publish(self.place_of(at));
                }
            }
            self.turn = room.turn;
            self.ended.copy_from_slice(&room.ended[..SLOTS]);
            for (at, cell) in cells.iter().enumerate() {
                self.place[at] = cell.sender.place.load(Ordering::SeqCst);
                self.end[at] = cell.sender.end.load(Ordering::SeqCst);
                if self.does[at] != Waits {
                    self.count[at] = 0;
                }
            }
            self.check();
            self
        }

        fn check(&self) {
            let asked = self.turn.and_then(|turn| turn.asked);
            if let Some(turn) = self.turn {
                assert_eq!(self.does[turn.waits], Waits);
            }
            for at in 0..SLOTS {
                assert!(self.count[at] <= 1, "two were ended for one");
                assert!(self.end[at] == QUIET || asked == Some(at));
                // The mark says whether one was ended, once its place came or
                // the turn is over.
                let coming = self.turn.is_some_and(|turn| turn.waits == at)
                    && asked.is_some_and(|sender| self.end[sender] == ENDED);
                assert_eq!(self.ended[at], self.count[at] == 1 && !coming);
            }
        }

        /// If no sender does anything more, one that waits gets a place, unless
        /// its peer has its share, or it had its try.
        fn settles(mut self) {
            let waiting = |world: &Self, at: usize| world.does[at] == Waits && world.count[at] == 0;
            for _ in 0..3 * SLOTS {
                if self.asking.is_some() {
                    self = self.after(Ask);
                }
                for at in 0..SLOTS {
                    if !self.told[at] {
                        self = self.after(Tell(at));
                    }
                    if matches!(self.does[at], Sends | Lags | Waits | Nothing) {
                        self = self.after(Look(at));
                    }
                    if !self.told[at] {
                        self = self.after(Tell(at));
                    }
                }
                for at in 0..SLOTS {
                    match self.does[at] {
                        Waits => self = self.after(Try(at, false)),
                        Complete => self = self.after(File(at, false)),
                        Leaves => self = self.after(Retire(at)),
                        _ => (),
                    }
                    if self.asking.is_some() {
                        self = self.after(Ask);
                    }
                }
            }
            assert!(self.turn.is_none(), "a turn without an end");
            for at in (0..SLOTS).filter(|at| waiting(&self, *at)) {
                assert!(!self.free() || self.limited(at), "a free place is kept");
                assert!(!self.published(Lags) || self.limited(at));
            }
        }
    }

    /// All that senders, the network and the worker can do, in every order.
    #[test]
    fn every_order_of_events_keeps_the_rule() {
        let mut seen = HashSet::from([World::new()]);
        // Each with the one before it and the step that led to it.
        let mut found = vec![(World::new(), 0, None)];
        let mut next = 0;
        while let Some(&(world, ..)) = found.get(next) {
            let told = |step: Option<Step>| {
                let mut at = next;
                let mut steps = vec![step];
                while at != 0 {
                    steps.push(found[at].2);
                    at = found[at].1;
                }
                steps.reverse();
                steps
            };
            let settles = std::panic::catch_unwind(|| world.settles());
            assert!(settles.is_ok(), "{world:?} after {:?}", told(None));
            let mut new = Vec::new();
            for step in world.steps() {
                let after = std::panic::catch_unwind(|| world.after(step));
                assert!(after.is_ok(), "{world:?} after {:?}", told(Some(step)));
                let after = after.unwrap();
                if seen.insert(after) {
                    new.push((after, next, Some(step)));
                }
            }
            found.extend(new);
            next += 1;
        }
        // Every situation that the rule speaks of came up.
        let some = |test: fn(&World) -> bool| seen.iter().any(test);
        assert!(some(|world| world.count == [1, 0, 1, 0]));
        assert!(some(|world| world.end.contains(&DECLINED)));
        assert!(some(|world| world
            .turn
            .is_some_and(|turn| world.limited(turn.waits))));
        println!("{} situations", seen.len());
    }
}
