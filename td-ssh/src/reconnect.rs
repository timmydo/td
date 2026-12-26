//! `Reconnect yes` (DESIGN.md, "Reconnecting"): how an interactive session
//! notices that its line is dead, and what happens until it has another.

use crate::client::{EscapeFilter, Logger, DEFAULT_ESCAPE, TICK};
use crate::error::{set_terminal_raw, Error, Result};
use crate::sys;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Seconds without a packet before the server is asked for one, and seconds the
/// question may then go unanswered. TCP sends a lost packet again after about 6 and
/// 13 seconds in all, so an outage of ten seconds ends nothing.
pub const ASK_AFTER: u32 = 5;
pub const PATIENCE: u32 = 15;
/// The same for a question sent because this machine now reaches the server from
/// another address: that is evidence already, and leaves room for four resends.
const MOVED_PATIENCE: u32 = 5;
/// And with the connection's own address gone from the machine too, where no answer
/// can arrive. More than one look, for a change caught halfway.
const GONE_PATIENCE: u32 = 2;
/// The wall clock this far ahead of the running one means the machine slept.
const SLEPT: Duration = Duration::from_secs(5);
/// Seconds before each attempt after the last one failed; the last repeats.
const PAUSES: &[u64] = &[0, 1, 2, 4, 5];
/// A connection that lasted this long was one, and the pauses start again.
pub const SETTLED: Duration = Duration::from_secs(30);
/// How long a line may be lost and still come back without a key: longer than a
/// router's or server's restart, a tunnel or a walk to another room, and about when a
/// person has gone to another machine, from which this one must not take the session.
const UNATTENDED: Duration = Duration::from_secs(5 * 60);
/// `ConnectTimeout` for an attempt, where none is configured: the system's own two
/// minutes would hold up the attempts that could succeed.
pub const ATTEMPT_LIMIT: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long an `O_NONBLOCK` terminal is left alone between reads.
const NOTHING_YET: Duration = Duration::from_millis(5);
/// Ctrl-C's status, which no loop around ssh takes for a lost line, as 255 is.
pub const INTERRUPTED: i32 = 130;
const CTRL_C: u8 = 3;

/// How this machine would reach the server now, against how the connection does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The same way, or not at all: a network that is away may come back as it was.
    Same,
    /// From another address, with the connection's own still held.
    Elsewhere,
    /// From another address, the connection's own being gone.
    Gone,
}

/// The address packets to `peer` leave from. Connecting a UDP socket sends nothing.
fn outgoing(peer: SocketAddr) -> Option<IpAddr> {
    let any = match peer {
        SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect(peer).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

pub fn route(peer: SocketAddr, ours: IpAddr) -> Route {
    match outgoing(peer) {
        Some(now) if now != ours => match UdpSocket::bind((ours, 0)) {
            Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => Route::Gone,
            _ => Route::Elsewhere,
        },
        _ => Route::Same,
    }
}

/// Notices a sleep: `Instant` stands still in one and the wall clock does not. A
/// clock set forward looks the same, and costs a question or a key.
pub struct SleepClock(Instant, SystemTime);

impl SleepClock {
    pub fn new() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    /// Whether the machine has slept since the last look.
    pub fn slept(&mut self) -> bool {
        self.look(Instant::now(), SystemTime::now())
    }

    fn look(&mut self, now: Instant, wall: SystemTime) -> bool {
        let Self(then, wall_then) = std::mem::replace(self, Self(now, wall));
        let ran = now.saturating_duration_since(then);
        wall.duration_since(wall_then)
            .is_ok_and(|passed| passed > ran.saturating_add(SLEPT))
    }
}

/// What tells a session that its line is dead: `Watch`, given this machine's seconds,
/// sleeps and route, and the connection's count of packets.
pub struct Lifeline {
    watch: Watch,
    clock: SleepClock,
    /// The server's address and this end's.
    ends: Option<(SocketAddr, IpAddr)>,
    /// When the last second counted was.
    counted: Instant,
    /// The packets `watch` knows of. It moves with a counted second only, or an answer
    /// that came between two ticks would never be heard.
    seen: u64,
}

impl Lifeline {
    pub fn new(ask_after: u32, patience: u32, ends: Option<(SocketAddr, IpAddr)>) -> Self {
        Self {
            watch: Watch::new(ask_after, patience),
            clock: SleepClock::new(),
            ends,
            counted: Instant::now(),
            seen: 0,
        }
    }

    /// A tick reached the session's loop, which has `arrivals` packets by now.
    pub fn tick(&mut self, arrivals: u64) -> Step {
        self.tick_at(Instant::now(), SystemTime::now(), arrivals)
    }

    fn tick_at(&mut self, now: Instant, wall: SystemTime, arrivals: u64) -> Step {
        if !self.another_second(now) {
            return Step::Nothing;
        }
        let arrived = arrivals != self.seen;
        self.seen = arrivals;
        let route = self
            .ends
            .map_or(Route::Same, |(peer, ours)| route(peer, ours));
        self.watch
            .second(arrived, route, self.clock.look(now, wall))
    }

    /// Ticks that waited in the queue while the loop was held up are not seconds of
    /// their own, however far apart it takes them: none but the first runs ahead of
    /// the clock. A tick may be a little late without costing the next one.
    fn another_second(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.counted) < TICK / 2 {
            return false;
        }
        let late = now.checked_sub(TICK / 4).unwrap_or(now);
        self.counted = late.max(self.counted + TICK);
        true
    }

    /// A key is on its way to the server.
    pub fn key(&mut self) -> Step {
        self.watch.key()
    }

    /// Whether the machine slept and has heard nothing since.
    pub fn slept(&mut self) -> bool {
        self.clock.slept() || self.watch.slept
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Send the server something it has to answer.
    Ask,
    Lost,
}

/// Decides from what arrives whether the line is alive, in seconds the client itself
/// ran through: time it was stopped or stuck counts against nobody.
struct Watch {
    ask_after: u32,
    patience: u32,
    quiet: u32,
    /// Seconds the oldest question has waited, and the same since the route changed.
    asked: Option<u32>,
    moved: Option<u32>,
    route: Route,
    /// Nothing has arrived since the machine slept.
    slept: bool,
}

impl Watch {
    fn new(ask_after: u32, patience: u32) -> Self {
        Self {
            ask_after: ask_after.max(1),
            patience: patience.max(1),
            quiet: 0,
            asked: None,
            moved: None,
            route: Route::Same,
            slept: false,
        }
    }

    /// One second passed, with or without a packet in it. What the route or a sleep
    /// says counts from this second: a packet before it proves nothing after it.
    fn second(&mut self, arrived: bool, route: Route, slept: bool) -> Step {
        if arrived {
            self.quiet = 0;
            self.asked = None;
            self.moved = None;
            self.slept = false;
        } else {
            self.quiet = self.quiet.saturating_add(1);
            self.asked = self.asked.map(|seconds| seconds.saturating_add(1));
            self.moved = self.moved.map(|seconds| seconds.saturating_add(1));
        }
        let changed = route != self.route;
        if changed {
            self.route = route;
            self.moved = (route != Route::Same).then_some(0);
        }
        if slept {
            // An answer due before the sleep has its whole time again: the network may
            // take seconds to come back.
            self.slept = true;
            self.asked = Some(0);
            self.moved = self.moved.map(|_| 0);
        }
        let moved_patience = match self.route {
            Route::Gone => GONE_PATIENCE,
            _ => MOVED_PATIENCE,
        };
        if self.asked.is_some_and(|seconds| seconds >= self.patience)
            || self.moved.is_some_and(|seconds| seconds >= moved_patience)
        {
            return Step::Lost;
        }
        let due = self.asked.is_none() && self.quiet >= self.ask_after;
        if due || slept || (changed && self.moved.is_some()) {
            self.asked.get_or_insert(0);
            return Step::Ask;
        }
        Step::Nothing
    }

    /// A key on its way. After a quiet second the person is about to wait for its
    /// echo, so the line is asked with it.
    fn key(&mut self) -> Step {
        if self.quiet == 0 || self.asked.is_some() {
            return Step::Nothing;
        }
        self.asked = Some(0);
        Step::Ask
    }
}

/// The private modes a full-screen program sets, and whether each is normally on.
/// The alternate screen is last, so the rest is put right on the screen it leaves.
const MODES: &[(u32, bool)] = &[
    (1, false),
    (7, true),
    (9, false),
    (25, true),
    (1000, false),
    (1002, false),
    (1003, false),
    (1004, false),
    (1005, false),
    (1006, false),
    (1015, false),
    (1016, false),
    (2004, false),
    (2026, false),
    (47, false),
    (1047, false),
    (1049, false),
];
const FIRST_SCREEN_MODE: u32 = 1 << 14;

#[derive(Clone, Copy, Default)]
enum Sequence {
    #[default]
    None,
    Escape,
    Csi,
    /// The number being read of a private mode sequence.
    Private(u32),
}

/// Which of `MODES` the far side has changed, as bits, read from its output.
#[derive(Default)]
pub struct Modes {
    sequence: Sequence,
    named: u32,
    changed: u32,
}

impl Modes {
    fn name(&mut self, number: u32) {
        for (at, (mode, _)) in MODES.iter().enumerate() {
            if *mode == number {
                self.named |= 1 << at;
            }
        }
    }

    fn set(&mut self, on: bool) {
        for (at, (_, normal)) in MODES.iter().enumerate() {
            let bit = 1 << at;
            if self.named & bit != 0 {
                if on == *normal {
                    self.changed &= !bit;
                } else {
                    self.changed |= bit;
                }
            }
        }
    }

    pub fn read(&mut self, output: &[u8]) {
        for byte in output {
            self.sequence = match (self.sequence, byte) {
                (_, 0x1b) => Sequence::Escape,
                (Sequence::Escape, b'[') => Sequence::Csi,
                (Sequence::Escape, b'c') => {
                    self.changed = 0;
                    Sequence::None
                }
                (Sequence::Csi, b'?') => {
                    self.named = 0;
                    Sequence::Private(0)
                }
                (Sequence::Private(number), b'0'..=b'9') => Sequence::Private(
                    number
                        .saturating_mul(10)
                        .saturating_add(u32::from(byte - b'0')),
                ),
                (Sequence::Private(number), b';' | b'h' | b'l') => {
                    self.name(number);
                    if *byte == b';' {
                        Sequence::Private(0)
                    } else {
                        self.set(*byte == b'h');
                        Sequence::None
                    }
                }
                _ => Sequence::None,
            };
        }
    }

    /// Puts the terminal back as a person's shell expects it: colours, character
    /// set, keypad and what the far side changed and can no longer change back.
    pub fn reset(&mut self, terminal: &mut impl Write) -> io::Result<()> {
        terminal.write_all(b"\x1b[m\x1b(B\x1b>")?;
        for (at, (mode, normal)) in MODES.iter().enumerate() {
            if self.changed & (1 << at) != 0 {
                let end = if *normal { 'h' } else { 'l' };
                write!(terminal, "\x1b[?{mode}{end}")?;
            }
        }
        if self.changed < FIRST_SCREEN_MODE {
            // Still on the screen the far side wrote to, perhaps mid-line.
            terminal.write_all(b"\r\n")?;
        }
        *self = Self::default();
        terminal.flush()
    }
}

/// Whether a connection reads the terminal, and has been asked to stop.
#[derive(Default)]
pub struct Reading {
    pub on: AtomicBool,
    pub stop: AtomicBool,
}

/// The raw terminal's keys, for one connection. Its reads end by themselves, so a
/// lost connection can give the terminal up without a key being pressed.
pub struct Keys(Arc<Reading>);

impl Keys {
    pub fn new(reading: Arc<Reading>) -> Self {
        reading.on.store(true, Ordering::SeqCst);
        Self(reading)
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.0.on.store(false, Ordering::SeqCst);
    }
}

/// One read under `Termios::raw_polled`: `None` when no key came in time, and zero
/// at the terminal's end, which such a read cannot tell from that by itself.
fn poll_keys(out: &mut [u8]) -> io::Result<Option<usize>> {
    match io::stdin().read(out) {
        Ok(0) => Ok(sys::window_size(io::stdin()).is_err().then_some(0)),
        Ok(got) => Ok(Some(got)),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            thread::sleep(NOTHING_YET);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

impl Read for Keys {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while !self.0.stop.load(Ordering::SeqCst) {
            if let Some(got) = poll_keys(out)? {
                return Ok(got);
            }
        }
        Ok(0)
    }
}

/// What `Chase` has its caller do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Wait,
    Try,
    /// Nobody may be here: stop, and say what key goes on.
    NeedKey,
}

/// When to try for a connection, and when only a person may.
pub struct Chase {
    failures: usize,
    next: Instant,
    until: Instant,
    needs_key: bool,
}

impl Chase {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            failures: 0,
            next: now,
            until: now,
            needs_key: false,
        }
    }

    fn start(&mut self, now: Instant) {
        self.needs_key = false;
        self.until = now + UNATTENDED;
        self.next = now;
    }

    /// A connection was lost. One that had only just come counts as a failure, or a
    /// server that ends each one at once would be asked without a pause.
    fn lost(&mut self, now: Instant, settled: bool) {
        self.start(now);
        if settled {
            self.failures = 0;
        } else {
            self.failed(now);
        }
    }

    /// True the first time the pause is as long as it gets, to say why once.
    fn failed(&mut self, now: Instant) -> bool {
        self.failures = self.failures.saturating_add(1);
        let last = PAUSES.len().saturating_sub(1);
        let pause = PAUSES.get(self.failures.min(last)).copied().unwrap_or(1);
        self.next = now + Duration::from_secs(pause);
        self.failures == last
    }

    /// Another network: what failed on the last one says nothing about it.
    fn network_changed(&mut self, now: Instant) {
        self.failures = 0;
        self.next = now;
    }

    /// True if this was the key waited for.
    fn key(&mut self, now: Instant) -> bool {
        let waited = self.needs_key;
        if waited {
            self.failures = 0;
            self.start(now);
        }
        waited
    }

    fn poll(&mut self, now: Instant, slept: bool, trying: bool) -> Next {
        if self.needs_key {
            Next::Wait
        } else if slept || now >= self.until {
            self.needs_key = true;
            Next::NeedKey
        } else if !trying && now >= self.next {
            Next::Try
        } else {
            Next::Wait
        }
    }
}

/// What an attempt, on its own thread, tells the terminal's.
pub enum News<T> {
    /// It has to ask the person something, and waits for the terminal.
    Ask(SyncSender<()>),
    Answered,
    Connected(T),
    /// Worth another attempt, or not.
    Failed(Error),
    Refused(Error),
}

/// Has `question` asked with the terminal in its hands. An attempt nobody waits for
/// any more asks nothing.
pub fn asking<T, A>(news: &Sender<News<T>>, question: impl FnOnce() -> Result<A>) -> Result<A> {
    let (given, wait) = mpsc::sync_channel(1);
    news.send(News::Ask(given)).map_err(|_| Error::Aborted)?;
    wait.recv().map_err(|_| Error::Aborted)?;
    let answer = question();
    let _ = news.send(News::Answered);
    answer
}

/// What the keys pressed while there is no connection mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Typed {
    /// `~` alone, which may be the first of `~.`.
    Nothing,
    Key,
    End,
}

fn typed_while_lost(escape: &mut EscapeFilter, keys: &[u8]) -> Typed {
    let mut key = false;
    if keys.is_empty() || keys.contains(&CTRL_C) || escape.pass(keys, |_| key = true) {
        Typed::End
    } else if key {
        Typed::Key
    } else {
        Typed::Nothing
    }
}

/// The lost connection's terminal and way out.
pub struct Lost<'a> {
    pub host: &'a str,
    pub logger: &'a Logger,
    /// The terminal as it was before td-ssh; it is raw, and polled.
    pub cooked: sys::Termios,
    pub peer: Option<SocketAddr>,
    /// The machine slept and has heard nothing since.
    pub slept: bool,
    /// The connection lasted `SETTLED`.
    pub settled: bool,
}

impl Lost<'_> {
    fn say(&self, what: std::fmt::Arguments<'_>) {
        self.logger.info_args(what);
    }

    fn need_key(&self) {
        self.say(format_args!(
            "Connection to {} lost. Press a key to reconnect, Ctrl-C ends.",
            self.host
        ));
    }

    /// The person answers the attempt's question on a cooked terminal, which nobody
    /// else reads meanwhile.
    fn lend<T>(&self, given: &SyncSender<()>, news: &Receiver<News<T>>) -> Option<News<T>> {
        let _ = sys::set_terminal_attributes(io::stdin(), &self.cooked);
        set_terminal_raw(false);
        let _ = given.send(());
        let answered = news.recv().ok();
        let _ = sys::set_terminal_attributes(io::stdin(), &self.cooked.raw_polled());
        set_terminal_raw(true);
        answered
    }

    /// Until there is a connection, or `None` when the person ends it. `start` begins
    /// one attempt; one that is given up is left to end by its own limits.
    pub fn chase<T>(
        &self,
        chase: &mut Chase,
        start: impl Fn(Sender<News<T>>) -> Result<()>,
    ) -> Result<Option<T>> {
        let mut clock = SleepClock::new();
        let mut slept = self.slept;
        let mut way = self.peer.and_then(outgoing);
        let mut looked = Instant::now();
        let mut attempt: Option<Receiver<News<T>>> = None;
        let mut escape = EscapeFilter::new(DEFAULT_ESCAPE);
        let mut typed = [0u8; 256];
        chase.lost(looked, self.settled);
        if !slept {
            self.say(format_args!(
                "Connection to {} lost, reconnecting. Ctrl-C ends.",
                self.host
            ));
        }
        loop {
            // The wait of this loop: what is typed goes nowhere.
            let got = poll_keys(&mut typed)?;
            slept |= clock.slept();
            if let Some(got) = got {
                let keys = typed.get(..got).unwrap_or_default();
                match typed_while_lost(&mut escape, keys) {
                    Typed::End => return Ok(None),
                    Typed::Key if chase.key(Instant::now()) => {
                        // The key may be the first thing since the machine woke.
                        slept = false;
                        self.say(format_args!("Reconnecting to {}.", self.host));
                    }
                    Typed::Key | Typed::Nothing => {}
                }
            }
            let now = Instant::now();
            if now.saturating_duration_since(looked) >= LOOK_EVERY {
                looked = now;
                let found = self.peer.and_then(outgoing);
                if found.is_some() && found != way {
                    way = found;
                    attempt = None;
                    chase.network_changed(now);
                }
            }
            match chase.poll(now, std::mem::take(&mut slept), attempt.is_some()) {
                Next::Wait => {}
                Next::NeedKey => {
                    attempt = None;
                    self.need_key();
                }
                Next::Try => {
                    let (sender, receiver) = mpsc::channel();
                    start(sender)?;
                    attempt = Some(receiver);
                }
            }
            let Some(receiver) = &attempt else {
                continue;
            };
            let mut news = match receiver.try_recv() {
                Ok(news) => Some(news),
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => None,
            };
            if let Some(News::Ask(given)) = &news {
                news = self.lend(given, receiver);
                // Someone is here, however long the answer took.
                clock = SleepClock::new();
                chase.until = Instant::now() + UNATTENDED;
            }
            let error = match news {
                Some(News::Ask(_) | News::Answered) => continue,
                Some(News::Connected(connection)) => {
                    // An attempt a sleep interrupted can still succeed on waking.
                    if clock.slept() {
                        slept = true;
                        attempt = None;
                        continue;
                    }
                    self.say(format_args!("Connected to {} again.", self.host));
                    return Ok(Some(connection));
                }
                // Ctrl-C at the attempt's own question.
                Some(News::Refused(Error::Aborted)) => return Ok(None),
                Some(News::Refused(error)) => return Err(error),
                Some(News::Failed(error)) => error,
                None => Error::refused("the attempt ended without a word"),
            };
            attempt = None;
            self.logger.debug_args(format_args!("{error}"));
            if chase.failed(Instant::now()) {
                self.say(format_args!("{error}. Still trying."));
            }
        }
    }
}

/// Takes what was typed since the terminal was last read, which was typed at no
/// session, so that it does not reach the next one.
pub fn discard_typed(cooked: &sys::Termios) {
    let mut rest = [0u8; 256];
    if sys::set_terminal_attributes(io::stdin(), &cooked.raw_now()).is_ok() {
        while matches!(io::stdin().read(&mut rest), Ok(1..)) {}
    }
    let _ = sys::set_terminal_attributes(io::stdin(), &cooked.raw_polled());
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn seconds(watch: &mut Watch, count: u32) -> Vec<Step> {
        (0..count)
            .map(|_| watch.second(false, Route::Same, false))
            .collect()
    }

    #[test]
    fn a_quiet_line_is_asked_and_given_fifteen_seconds() {
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        let steps = seconds(&mut watch, 20);
        for (at, step) in steps.iter().enumerate() {
            let wanted = match at + 1 {
                5 => Step::Ask,
                20 => Step::Lost,
                _ => Step::Nothing,
            };
            assert_eq!(*step, wanted, "second {}", at + 1);
        }
        // An answer at any time starts it all again.
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        for _ in 0..10 {
            assert!(!seconds(&mut watch, 19).contains(&Step::Lost));
            assert_eq!(watch.second(true, Route::Same, false), Step::Nothing);
        }
        // What ServerAliveInterval and its count say instead.
        let steps = seconds(&mut Watch::new(1, 2), 3);
        assert_eq!(steps, [Step::Ask, Step::Nothing, Step::Lost]);
    }

    #[test]
    fn a_key_asks_only_after_a_quiet_second_and_only_once() {
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        assert_eq!(watch.key(), Step::Nothing);
        seconds(&mut watch, 1);
        assert_eq!(watch.key(), Step::Ask);
        assert_eq!(watch.key(), Step::Nothing);
        let steps = seconds(&mut watch, 15);
        assert!(!steps[..14].contains(&Step::Lost));
        assert_eq!(steps[14], Step::Lost);
    }

    #[test]
    fn a_new_address_shortens_the_wait_and_an_answer_ends_it() {
        for (route, patience) in [(Route::Elsewhere, 5), (Route::Gone, 2)] {
            let mut watch = Watch::new(ASK_AFTER, PATIENCE);
            // The packet of the same second came before the change.
            assert_eq!(watch.second(true, route, false), Step::Ask);
            for _ in 1..patience {
                assert_eq!(watch.second(false, route, false), Step::Nothing);
            }
            assert_eq!(watch.second(false, route, false), Step::Lost);
        }
        // A cable plugged in beside a Wi-Fi that still works.
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        assert_eq!(watch.second(false, Route::Elsewhere, false), Step::Ask);
        assert_eq!(watch.second(true, Route::Elsewhere, false), Step::Nothing);
        for _ in 0..4 {
            assert_eq!(watch.second(false, Route::Elsewhere, false), Step::Nothing);
        }
        assert_eq!(watch.second(false, Route::Elsewhere, false), Step::Ask);
        assert_eq!(watch.second(false, Route::Elsewhere, false), Step::Nothing);
        // It is unplugged, and the connection's own way is back.
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        watch.second(false, Route::Elsewhere, false);
        watch.second(false, Route::Elsewhere, false);
        assert!(!seconds(&mut watch, 10).contains(&Step::Lost));
    }

    /// A Wi-Fi that drops and takes the same address again looks like no route at all
    /// and then the same one: nothing but the ordinary patience applies.
    #[test]
    fn a_network_that_is_away_is_not_a_move() {
        let ours = IpAddr::from([127, 0, 0, 1]);
        let peer = SocketAddr::from(([127, 0, 0, 1], 22));
        assert_eq!(route(peer, ours), Route::Same);
        // No route to it from here: a v4 socket has none to a v6 peer's address.
        assert_eq!(
            route(SocketAddr::from(([255, 255, 255, 255], 9)), ours),
            Route::Same
        );
        assert_eq!(route(peer, IpAddr::from([192, 0, 2, 1])), Route::Gone);
        let held = IpAddr::from([127, 0, 0, 2]);
        assert_eq!(route(peer, held), Route::Elsewhere);
    }

    #[test]
    fn a_sleep_asks_at_once_and_is_remembered_until_an_answer() {
        let mut watch = Watch::new(ASK_AFTER, PATIENCE);
        assert_eq!(watch.second(true, Route::Same, true), Step::Ask);
        assert!(watch.slept);
        assert!(!seconds(&mut watch, 14).contains(&Step::Lost));
        assert!(watch.slept);
        watch.second(true, Route::Same, false);
        assert!(!watch.slept);

        // One asked, and one that had moved too, just before: all of it again.
        for (route, patience) in [(Route::Same, 15), (Route::Elsewhere, 5)] {
            let mut watch = Watch::new(ASK_AFTER, PATIENCE);
            seconds(&mut watch, 19 - patience);
            for _ in 0..patience {
                assert_ne!(watch.second(false, route, false), Step::Lost);
            }
            assert_eq!(watch.second(false, route, true), Step::Ask, "{route:?}");
            for _ in 1..patience {
                assert_eq!(watch.second(false, route, false), Step::Nothing);
            }
            assert_eq!(watch.second(false, route, false), Step::Lost);
        }

        let (now, wall) = (Instant::now(), SystemTime::now());
        let mut clock = SleepClock(now, wall);
        let after = |s: u64| Duration::from_secs(s);
        assert!(!clock.look(now + after(60), wall + after(64)));
        assert!(clock.look(now + after(61), wall + after(3600)));
        assert!(!clock.look(now + after(62), wall + after(3601)));
        // Set back is no sleep.
        assert!(!clock.look(now + after(63), wall));
    }

    /// A lifeline whose clocks a test turns: `at` is seconds the machine ran, `slept`
    /// those it slept.
    struct Turned {
        line: Lifeline,
        start: (Instant, SystemTime),
        slept: f64,
    }

    impl Turned {
        fn new() -> Self {
            let line = Lifeline::new(ASK_AFTER, PATIENCE, None);
            let start = (line.clock.0, line.clock.1);
            Self {
                line,
                start,
                slept: 0.0,
            }
        }

        fn tick(&mut self, at: f64, arrivals: u64) -> Step {
            let (now, wall) = self.start;
            self.line.tick_at(
                now + Duration::from_secs_f64(at),
                wall + Duration::from_secs_f64(at + self.slept),
                arrivals,
            )
        }

        /// Quiet from here on, for the second after which it is given up.
        fn lost_at(&mut self, from: u32, arrivals: u64) -> u32 {
            (from..from + 60)
                .find(|at| self.tick(f64::from(*at), arrivals) == Step::Lost)
                .unwrap()
        }
    }

    #[test]
    fn an_answer_between_two_close_ticks_is_heard() {
        let mut line = Turned::new();
        for at in 1..5 {
            assert_eq!(line.tick(f64::from(at), 0), Step::Nothing);
        }
        // This tick is late, and the server answers before the next.
        assert_eq!(line.tick(5.9, 0), Step::Ask);
        assert_eq!(line.tick(6.0, 1), Step::Nothing);
        // Quiet since: asked again at 12 and given up 15 s after that.
        assert_eq!(line.tick(7.0, 1), Step::Nothing);
        assert_eq!(line.lost_at(8, 1), 27);
    }

    /// The loop was held up in a write, and the ticks of that time come all at once.
    #[test]
    fn ticks_that_waited_are_one_second_and_lose_no_answer() {
        for answered_after in 0..10 {
            let mut line = Turned::new();
            for at in 1..=5 {
                line.tick(f64::from(at), 0);
            }
            for tick in 0..10 {
                let arrivals = u64::from(tick > answered_after);
                let step = line.tick(15.0 + f64::from(tick) / 1000.0, arrivals);
                assert_eq!(step, Step::Nothing, "{answered_after} {tick}");
            }
            // Heard with the next second, and the quiet starts there.
            assert_eq!(line.tick(16.0, 1), Step::Nothing);
            assert_eq!(line.lost_at(17, 1), 36, "{answered_after}");
        }
        // Nobody answered: one second of the ten counts.
        let mut line = Turned::new();
        for at in 1..=5 {
            line.tick(f64::from(at), 0);
        }
        for tick in 0..10 {
            line.tick(15.0 + f64::from(tick) / 1000.0, 0);
        }
        assert_eq!(line.lost_at(16, 0), 29);
    }

    /// Taken half a second apart, a queue of them would halve every patience.
    #[test]
    fn ticks_that_waited_do_not_run_ahead_of_the_clock() {
        let mut line = Turned::new();
        let counted = (0..40)
            .filter(|half| line.line.another_second(line.start.0 + TICK / 2 * *half))
            .count();
        assert!((19..=21).contains(&counted), "{counted}");
        // One that is late takes nothing from those after it.
        let line = &mut Turned::new();
        let start = line.start.0;
        for at in [1000, 2200, 3000, 4100, 5000] {
            let now = start + Duration::from_millis(at);
            assert!(line.line.another_second(now), "{at}");
        }
    }

    #[test]
    fn an_answer_after_a_sleep_is_heard_whatever_ticks_waited() {
        let mut line = Turned::new();
        for at in 1..=3 {
            line.tick(f64::from(at), 1);
        }
        line.slept = 3600.0;
        assert_eq!(line.tick(3.6, 1), Step::Ask);
        assert!(line.line.watch.slept);
        // Ticks from before the sleep, with the answer among them.
        for (at, arrivals) in [(3.61, 1), (3.62, 2), (3.63, 2)] {
            assert_eq!(line.tick(at, arrivals), Step::Nothing);
        }
        assert!(line.line.watch.slept);
        assert_eq!(line.tick(4.6, 2), Step::Nothing);
        assert!(!line.line.watch.slept);
        assert_eq!(line.tick(5.6, 2), Step::Nothing);

        // Slept in the half second in which no tick counts: the next one says so.
        let mut line = Turned::new();
        line.tick(1.0, 0);
        line.slept = 3600.0;
        assert_eq!(line.tick(1.1, 0), Step::Nothing);
        assert_eq!(line.tick(2.1, 0), Step::Ask);
        assert!(line.line.watch.slept);
    }

    #[test]
    fn modes_are_found_across_chunks_and_undone_with_the_screen_last() {
        let undone = |chunks: &[&[u8]]| {
            let mut modes = Modes::default();
            for chunk in chunks {
                modes.read(chunk);
            }
            let mut out = Vec::new();
            modes.reset(&mut out).unwrap();
            // A second time there is nothing left to undo.
            let mut again = Vec::new();
            modes.reset(&mut again).unwrap();
            assert_eq!(again, b"\x1b[m\x1b(B\x1b>\r\n");
            String::from_utf8(out)
                .unwrap()
                .strip_prefix("\x1b[m\x1b(B\x1b>")
                .unwrap()
                .to_string()
        };
        assert_eq!(undone(&[b"plain [?25l text"]), "\r\n");
        assert_eq!(
            undone(&[
                b"\x1b[?10",
                b"49h\x1b",
                b"[?7;25l\x1b[?1000;1006;200",
                b"4h"
            ]),
            "\x1b[?7h\x1b[?25h\x1b[?1000l\x1b[?1006l\x1b[?2004l\x1b[?1049l"
        );
        // Changed back by the far side, an unknown one, and a full reset.
        assert_eq!(
            undone(&[b"\x1b[?25l\x1b[?2004h\x1b[?25h"]),
            "\x1b[?2004l\r\n"
        );
        assert_eq!(undone(&[b"\x1b[?99999999999999h\x1b[4h\x1b[?1$h"]), "\r\n");
        assert_eq!(undone(&[b"\x1b[?1049h\x1bc"]), "\r\n");
        assert_eq!(MODES[FIRST_SCREEN_MODE.trailing_zeros() as usize].0, 47);
    }

    #[test]
    fn attempts_pause_up_to_five_seconds_and_a_new_network_starts_again() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut chase = Chase::new();
        chase.lost(start, true);
        let mut now = start;
        let mut tried = Vec::new();
        let mut said = 0;
        while now < at(30) {
            if chase.poll(now, false, false) == Next::Try {
                tried.push(now.duration_since(start).as_secs());
                said += u32::from(chase.failed(now));
            }
            now += Duration::from_secs(1);
        }
        assert_eq!(tried, [0, 1, 3, 7, 12, 17, 22, 27]);
        assert_eq!(said, 1);
        assert_eq!(chase.poll(at(30), false, false), Next::Wait);
        chase.network_changed(at(30));
        assert_eq!(chase.poll(at(30), false, true), Next::Wait);
        assert_eq!(chase.poll(at(30), false, false), Next::Try);
        // A connection that comes and goes is not asked for without a pause.
        chase.failed(at(30));
        chase.lost(at(31), false);
        assert_eq!(chase.poll(at(31), false, false), Next::Wait);
        assert_eq!(chase.poll(at(33), false, false), Next::Try);
        chase.lost(at(90), true);
        assert_eq!(chase.poll(at(90), false, false), Next::Try);
    }

    /// Each session is lost as soon as it is there, a tenth of a second after the try.
    #[test]
    fn a_server_that_ends_every_session_at_once_is_asked_every_five_seconds() {
        let start = Instant::now();
        let mut chase = Chase::new();
        chase.lost(start, false);
        let mut tried = Vec::new();
        for tenth in 0..600 {
            let now = start + Duration::from_millis(tenth * 100);
            if chase.poll(now, false, false) == Next::Try {
                tried.push(tenth / 10);
                chase.lost(now + Duration::from_millis(100), false);
            }
        }
        assert_eq!(tried, [1, 3, 7, 12, 17, 22, 27, 32, 37, 42, 48, 53, 58]);
    }

    #[test]
    fn a_tilde_waits_for_its_dot_and_every_other_key_goes_on() {
        let run = |reads: &[&[u8]]| {
            let mut escape = EscapeFilter::new(DEFAULT_ESCAPE);
            reads
                .iter()
                .map(|keys| typed_while_lost(&mut escape, keys))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(&[b"~", b"."]), [Typed::Nothing, Typed::End]);
        assert_eq!(run(&[b"~", b"x"]), [Typed::Nothing, Typed::Key]);
        assert_eq!(run(&[b"~."]), [Typed::End]);
        // Return is a key, and the next line may still begin with `~.`.
        assert_eq!(
            run(&[b"\r", b"~", b"."]),
            [Typed::Key, Typed::Nothing, Typed::End]
        );
        assert_eq!(run(&[b"x\x03"]), [Typed::End]);
        assert_eq!(run(&[b"~", b"\x03"]), [Typed::Nothing, Typed::End]);
        // The terminal's end.
        assert_eq!(run(&[b""]), [Typed::End]);
    }

    #[test]
    fn after_a_sleep_or_five_minutes_only_a_key_goes_on() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut chase = Chase::new();
        chase.lost(start, true);
        assert!(!chase.key(at(1)));
        assert_eq!(chase.poll(at(2), true, true), Next::NeedKey);
        chase.network_changed(at(3));
        assert_eq!(chase.poll(at(3), true, false), Next::Wait);
        assert!(chase.key(at(4)));
        assert_eq!(chase.poll(at(4), false, false), Next::Try);
        assert_eq!(chase.poll(at(303), false, true), Next::Wait);
        assert_eq!(chase.poll(at(304), false, true), Next::NeedKey);
        assert_eq!(chase.poll(at(9999), false, false), Next::Wait);
    }
}
