//! The open-with card's request (td-pdf/DESIGN.md §8.5, "Open with";
//! td-compositor/DESIGN.md, "Open with"): one private Wayland connection
//! per request, with no surface, that asks the compositor to let the person
//! choose a handler, or say whether to open a session ("Opening a session from
//! a link"), and reports the answer.
//!
//! The portal asks; it never answers. The compositor draws the card, takes
//! the person's pick, starts the handler itself and tells this connection
//! which it was. Like the FileChooser dialog's connection it asserts the
//! private registry is exactly td's (`dialog::EXPECTED_GLOBALS`) before it
//! binds the manager, and keeps itself alive with a `wl_display.sync`
//! every ten seconds under the compositor's 30-second inactivity timeout.
//! Shutting down the stream it hands back withdraws the request.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use td_ui::wire::{header, Builder, Cursor, HEADER_SIZE};

type Result<T> = std::result::Result<T, String>;

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const SYNC: u32 = 3;
const MANAGER: u32 = 4;
const CHOICE: u32 = 5;
/// The first id a keepalive pulse takes; each takes the next.
const FIRST_PULSE: u32 = 6;
/// The connect and the registry's roundtrip share this bound.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// The compositor answers within 79 seconds: up to 3 for root's installed
/// set, the card's 60, the 15 a picked start has for root's answer, and
/// its one-second ticks.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);
const PULSE_INTERVAL: Duration = Duration::from_secs(10);
const READ_TICK: Duration = Duration::from_millis(500);
/// The largest event the request accepts: a registry global's interface
/// name or the chosen handler's, well under it.
const RECEIVE_BYTES: usize = 512;
const MANAGER_INTERFACE: &str = "td_portal_manager_v1";
const MANAGER_VERSION: u32 = 3;
/// What the compositor names as chosen when the person agreed to a session.
pub const SESSION: &str = "session";
const CHOSEN: u16 = 0;
const CANCELLED: u16 = 1;
const REFUSED: u16 = 2;

/// The question on the card.
#[derive(Debug)]
pub enum Asks {
    /// Which handler opens a document.
    Handler {
        /// The handlers to offer, space-separated application names.
        handlers: &'static str,
        /// The document's name, already in the handoff's alphabet.
        file: String,
    },
    /// Whether a terminal opens at the session of this link, already in the
    /// link's grammar.
    Session(String),
}

/// What one request asks the compositor. The worker hands it back with
/// the answer, so the caller keeps its strings without a copy.
#[derive(Debug)]
pub struct ChooserConfig {
    pub socket: &'static str,
    pub asks: Asks,
    /// The caller's application, or empty.
    pub caller: String,
    /// The lane the request's connect takes: one chooser connects at a
    /// time, beside the FileChooser dialog's lane.
    pub connector: Arc<AtomicBool>,
}

/// The compositor's answer.
#[derive(Debug, Eq, PartialEq)]
pub enum Answer {
    /// The person picked this handler, and root accepted its start; or they
    /// agreed to `SESSION`, and root was asked for its terminal.
    Chosen(String),
    /// The person cancelled, another overlay took the card down, or it
    /// expired.
    Cancelled,
    /// No card was shown, or the picked handler's start was refused.
    Refused,
}

#[derive(Debug)]
pub enum Notice {
    /// The connected stream, whose shutdown withdraws the request.
    Connected(UnixStream),
    /// The answer, and the request handed back.
    Answered(Result<Answer>, ChooserConfig),
}

/// Starts the request on a worker of its own. Its outcome reaches `notice`
/// whatever the connection does; a spawn failure is the only error here.
pub fn spawn<F>(config: ChooserConfig, notice: F) -> Result<()>
where
    F: Fn(Notice) -> Result<()> + Send + 'static,
{
    thread::Builder::new()
        .name("td-portal-open-with".into())
        .spawn(move || {
            let answer = run(&config, &notice);
            let _ = notice(Notice::Answered(answer, config));
        })
        .map(|_| ())
        .map_err(|_| "the open-with request's worker could not start".into())
}

fn run<F: Fn(Notice) -> Result<()>>(config: &ChooserConfig, notice: &F) -> Result<Answer> {
    let deadline = Instant::now()
        .checked_add(HANDSHAKE_TIMEOUT)
        .ok_or("open-with handshake deadline overflowed")?;
    let socket = config.socket;
    let lane = Arc::clone(&config.connector);
    let stream = crate::dialog::bounded_connect(lane, deadline, move || {
        crate::dialog::connect_blocking_until(Path::new(socket), deadline)
    })?;
    let canceller = stream
        .try_clone()
        .map_err(|_| "the open-with connection cannot be shared")?;
    notice(Notice::Connected(canceller))?;
    let mut connection = Connection::new(stream)?;
    connection.handshake(deadline)?;
    connection.ask(config)?;
    connection.await_answer()
}

/// One event: its object, opcode and payload.
struct Event<'a> {
    object: u32,
    opcode: u16,
    payload: &'a [u8],
}

/// The request's side of the private connection: received bytes in a
/// fixed buffer, so nothing it reads grows without bound.
struct Connection {
    stream: UnixStream,
    received: [u8; RECEIVE_BYTES],
    /// Bytes of `received` filled, and of them the event last handed out,
    /// discarded on the next read.
    filled: usize,
    consumed: usize,
    /// The keepalive callback in flight, if any, and the next pulse's id.
    pulse: Option<u32>,
    next_pulse: u32,
}

impl Connection {
    fn new(stream: UnixStream) -> Result<Self> {
        stream
            .set_read_timeout(Some(READ_TICK))
            .map_err(|_| "the open-with connection's reads cannot be bounded")?;
        Ok(Self {
            stream,
            received: [0; RECEIVE_BYTES],
            filled: 0,
            consumed: 0,
            pulse: None,
            next_pulse: FIRST_PULSE,
        })
    }

    fn send(&mut self, object: u32, opcode: u16, body: Builder) -> Result<()> {
        let message = body.message(object, opcode)?;
        self.stream
            .write_all(&message)
            .map_err(|_| "the open-with connection cannot be written".into())
    }

    /// The next whole event, or None when `READ_TICK` passes without one.
    fn receive(&mut self) -> Result<Option<Event<'_>>> {
        // `consumed` is only ever a size `receive` checked lies within
        // `filled`; checked again so the copy can never be out of range.
        if self.consumed > self.filled || self.filled > RECEIVE_BYTES {
            return Err("the open-with receive buffer is inconsistent".into());
        }
        self.received.copy_within(self.consumed..self.filled, 0);
        self.filled = self.filled.saturating_sub(self.consumed);
        self.consumed = 0;
        if !self.whole()? {
            let space = self
                .received
                .get_mut(self.filled..)
                .ok_or("the open-with receive buffer is inconsistent")?;
            if space.is_empty() {
                return Err("the compositor sent an event larger than the request takes".into());
            }
            match self.stream.read(space) {
                Ok(0) => return Err("the compositor closed the open-with connection".into()),
                Ok(read) => self.filled = self.filled.saturating_add(read),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(None)
                }
                Err(_) => return Err("the open-with connection cannot be read".into()),
            }
            if !self.whole()? {
                return Ok(None);
            }
        }
        let filled = self.received.get(..self.filled).ok_or("short buffer")?;
        let Some((object, opcode, size)) = header(filled)? else {
            return Ok(None);
        };
        let payload = filled.get(HEADER_SIZE..size).ok_or("short event")?;
        self.consumed = size;
        Ok(Some(Event {
            object,
            opcode,
            payload,
        }))
    }

    /// Whether a whole event is buffered.
    fn whole(&self) -> Result<bool> {
        let filled = self.received.get(..self.filled).ok_or("short buffer")?;
        Ok(header(filled)?.is_some_and(|(_, _, size)| size <= self.filled))
    }

    /// Reads the registry, asserts it is exactly td's private one, and binds
    /// the manager.
    fn handshake(&mut self, deadline: Instant) -> Result<()> {
        let mut registry = Builder::new();
        registry.u32(REGISTRY);
        self.send(DISPLAY, 1, registry)?;
        let mut sync = Builder::new();
        sync.u32(SYNC);
        self.send(DISPLAY, 0, sync)?;
        // Each expected global once, at its exact version, and nothing
        // else, so a foreign or tampered compositor is refused before
        // anything is asked of it, as the dialog refuses one.
        let expected = &crate::dialog::EXPECTED_GLOBALS;
        let mut seen = 0u32;
        let mut manager = None;
        loop {
            if Instant::now() >= deadline {
                return Err("the private registry did not arrive in time".into());
            }
            let Some(event) = self.receive()? else {
                continue;
            };
            match (event.object, event.opcode) {
                (REGISTRY, 0) => {
                    let mut args = Cursor::new(event.payload);
                    let name = args.u32()?;
                    let interface = args.string()?;
                    let version = args.u32()?;
                    args.finish()?;
                    let at = expected
                        .iter()
                        .position(|global| *global == (interface.as_str(), version))
                        .ok_or("the private registry advertised a global td's does not")?;
                    let bit = 1u32.checked_shl(u32::try_from(at).map_err(|_| "index")?);
                    let bit = bit.ok_or("the private registry is too large")?;
                    if seen & bit != 0 {
                        return Err("the private registry advertised a global twice".into());
                    }
                    seen |= bit;
                    if interface == MANAGER_INTERFACE {
                        manager = Some(name);
                    }
                }
                (SYNC, 0) => break,
                (DISPLAY, 1) => {}
                _ => return Err("the compositor sent an unexpected event".into()),
            }
        }
        let all = 1u32
            .checked_shl(u32::try_from(expected.len()).map_err(|_| "length")?)
            .map(|bit| bit - 1)
            .ok_or("the private registry is too large")?;
        if seen != all {
            return Err("the private registry lacks a global td's has".into());
        }
        let name = manager.ok_or("the private registry has no portal manager")?;
        let mut bind = Builder::new();
        bind.u32(name);
        bind.string(MANAGER_INTERFACE)?;
        bind.u32(MANAGER_VERSION);
        bind.u32(MANAGER);
        self.send(REGISTRY, 0, bind)
    }

    fn ask(&mut self, config: &ChooserConfig) -> Result<()> {
        let mut request = Builder::new();
        request.u32(CHOICE);
        let opcode = match &config.asks {
            Asks::Handler { handlers, file } => {
                request.string(handlers)?;
                request.string(&config.caller)?;
                request.string(file)?;
                3
            }
            Asks::Session(link) => {
                request.string(link)?;
                request.string(&config.caller)?;
                4
            }
        };
        self.send(MANAGER, opcode, request)
    }

    /// Waits for the choice's answer, pulsing the connection alive, and
    /// destroys the choice once it has one.
    fn await_answer(&mut self) -> Result<Answer> {
        let started = Instant::now();
        let mut last_pulse = started;
        loop {
            let now = Instant::now();
            if now.saturating_duration_since(started) >= ANSWER_TIMEOUT {
                return Err("the compositor did not answer the open-with request".into());
            }
            if now.saturating_duration_since(last_pulse) >= PULSE_INTERVAL {
                self.pulse_once()?;
                last_pulse = now;
            }
            let pulse = self.pulse;
            let Some(event) = self.receive()? else {
                continue;
            };
            let answer = match (event.object, event.opcode) {
                (CHOICE, CHOSEN) => {
                    let mut args = Cursor::new(event.payload);
                    let name = args.string()?;
                    args.finish()?;
                    Answer::Chosen(name)
                }
                (CHOICE, CANCELLED) => Answer::Cancelled,
                (CHOICE, REFUSED) => Answer::Refused,
                (DISPLAY, 0) => return Err("the compositor refused the open-with request".into()),
                (DISPLAY, 1) => continue,
                (object, 0) if Some(object) == pulse => {
                    self.pulse = None;
                    continue;
                }
                _ => return Err("the compositor sent an unexpected event".into()),
            };
            // A courtesy: the connection closes next either way, and the
            // answer, received, stands.
            let _ = self.send(CHOICE, 0, Builder::new());
            return Ok(answer);
        }
    }

    /// One keepalive `wl_display.sync`. One still unanswered a whole
    /// interval later is a stalled peer, which ends the request.
    fn pulse_once(&mut self) -> Result<()> {
        if self.pulse.is_some() {
            return Err("the compositor did not answer the keepalive pulse".into());
        }
        let callback = self.next_pulse;
        self.next_pulse = self
            .next_pulse
            .checked_add(1)
            .ok_or("the open-with connection ran out of ids")?;
        let mut sync = Builder::new();
        sync.u32(callback);
        self.send(DISPLAY, 0, sync)?;
        self.pulse = Some(callback);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_ui::wire::{take, Message};

    /// A compositor's side of the connection, for a test to play.
    struct Peer {
        stream: UnixStream,
        pending: Vec<u8>,
    }

    impl Peer {
        fn next(&mut self) -> Message {
            loop {
                if let Some(message) = take(&mut self.pending).unwrap() {
                    return message;
                }
                let mut chunk = [0u8; 4096];
                let read = self.stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the request closed its connection");
                self.pending.extend_from_slice(&chunk[..read]);
            }
        }

        fn send(&mut self, object: u32, opcode: u16, body: Builder) {
            self.stream
                .write_all(&body.message(object, opcode).unwrap())
                .unwrap();
        }

        /// Answers the registry roundtrip with `globals`.
        fn registry(&mut self, globals: &[(&str, u32)]) {
            let get = self.next();
            assert_eq!((get.object, get.opcode), (DISPLAY, 1));
            let sync = self.next();
            assert_eq!((sync.object, sync.opcode), (DISPLAY, 0));
            for (name, (interface, version)) in (1u32..).zip(globals) {
                let mut global = Builder::new();
                global.u32(name);
                global.string(interface).unwrap();
                global.u32(*version);
                self.send(REGISTRY, 0, global);
            }
            let mut done = Builder::new();
            done.u32(0);
            self.send(SYNC, 0, done);
        }
    }

    fn pair() -> (Connection, Peer) {
        let (request, compositor) = UnixStream::pair().unwrap();
        compositor
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let peer = Peer {
            stream: compositor,
            pending: Vec::new(),
        };
        (Connection::new(request).unwrap(), peer)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn the_request_binds_the_manager_and_reads_the_pick() {
        let (mut connection, mut peer) = pair();
        let compositor = thread::spawn(move || {
            peer.registry(&crate::dialog::EXPECTED_GLOBALS);
            let bind = peer.next();
            assert_eq!((bind.object, bind.opcode), (REGISTRY, 0));
            let mut args = Cursor::new(&bind.payload);
            assert_eq!(args.u32().unwrap(), 11);
            assert_eq!(args.string().unwrap(), MANAGER_INTERFACE);
            assert_eq!(args.u32().unwrap(), MANAGER_VERSION);
            assert_eq!(args.u32().unwrap(), MANAGER);
            let choose = peer.next();
            assert_eq!((choose.object, choose.opcode), (MANAGER, 3));
            let mut args = Cursor::new(&choose.payload);
            assert_eq!(args.u32().unwrap(), CHOICE);
            assert_eq!(args.string().unwrap(), "firefox");
            assert_eq!(args.string().unwrap(), "mail");
            assert_eq!(args.string().unwrap(), "a.pdf");
            let mut chosen = Builder::new();
            chosen.string("firefox").unwrap();
            peer.send(CHOICE, CHOSEN, chosen);
            let destroy = peer.next();
            assert_eq!((destroy.object, destroy.opcode), (CHOICE, 0));
        });
        connection.handshake(deadline()).unwrap();
        let handlers = Asks::Handler {
            handlers: "firefox",
            file: "a.pdf".into(),
        };
        connection.ask(&config(handlers, "mail")).unwrap();
        assert_eq!(
            connection.await_answer().unwrap(),
            Answer::Chosen("firefox".into())
        );
        compositor.join().unwrap();
    }

    fn config(asks: Asks, caller: &str) -> ChooserConfig {
        ChooserConfig {
            socket: "",
            asks,
            caller: caller.into(),
            connector: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A session is asked about by its link and its caller alone, and a yes
    /// is `SESSION`, never a handler's name.
    #[test]
    fn a_session_is_asked_about_with_its_link() {
        let (mut connection, mut peer) = pair();
        let link = "td-mux://tdbox2/codex";
        connection
            .ask(&config(Asks::Session(link.into()), "web"))
            .unwrap();
        let ask = peer.next();
        assert_eq!((ask.object, ask.opcode), (MANAGER, 4));
        let mut args = Cursor::new(&ask.payload);
        assert_eq!(args.u32().unwrap(), CHOICE);
        assert_eq!(args.string().unwrap(), link);
        assert_eq!(args.string().unwrap(), "web");
        args.finish().unwrap();
        let mut chosen = Builder::new();
        chosen.string(SESSION).unwrap();
        peer.send(CHOICE, CHOSEN, chosen);
        assert_eq!(
            connection.await_answer().unwrap(),
            Answer::Chosen(SESSION.into())
        );
    }

    #[test]
    fn a_registry_other_than_tds_is_refused_before_anything_is_bound() {
        let mut twice = crate::dialog::EXPECTED_GLOBALS.to_vec();
        twice.push(("wl_seat", 7));
        let mut shifted = crate::dialog::EXPECTED_GLOBALS.to_vec();
        shifted.pop();
        shifted.push((MANAGER_INTERFACE, 1));
        for globals in [
            crate::dialog::EXPECTED_GLOBALS[..10].to_vec(),
            twice,
            shifted,
        ] {
            let (mut connection, mut peer) = pair();
            let compositor = thread::spawn(move || peer.registry(&globals));
            assert!(connection.handshake(deadline()).is_err());
            compositor.join().unwrap();
        }
    }

    #[test]
    fn cancelled_and_refused_answers_and_a_closed_compositor() {
        for (opcode, answer) in [(CANCELLED, Answer::Cancelled), (REFUSED, Answer::Refused)] {
            let (mut connection, mut peer) = pair();
            peer.send(CHOICE, opcode, Builder::new());
            assert_eq!(connection.await_answer().unwrap(), answer);
        }
        let (mut connection, peer) = pair();
        drop(peer);
        assert!(connection.await_answer().is_err());
        // An event the request never asked for ends it.
        let (mut connection, mut peer) = pair();
        peer.send(MANAGER, 0, Builder::new());
        assert!(connection.await_answer().is_err());
    }

    /// Events split across reads, and several in one read, are each read
    /// whole.
    #[test]
    fn events_are_read_whole_whatever_the_reads() {
        let (mut connection, mut peer) = pair();
        let mut first = Builder::new();
        first.u32(7);
        let bytes = first.message(DISPLAY, 1).unwrap();
        let (head, tail) = bytes.split_at(5);
        peer.stream.write_all(head).unwrap();
        assert!(connection.receive().unwrap().is_none());
        peer.stream.write_all(tail).unwrap();
        let mut two = Builder::new().message(CHOICE, CANCELLED).unwrap();
        two.extend(Builder::new().message(CHOICE, REFUSED).unwrap());
        peer.stream.write_all(&two).unwrap();
        let event = connection.receive().unwrap().unwrap();
        assert_eq!((event.object, event.opcode), (DISPLAY, 1));
        let event = connection.receive().unwrap().unwrap();
        assert_eq!((event.object, event.opcode), (CHOICE, CANCELLED));
        let event = connection.receive().unwrap().unwrap();
        assert_eq!((event.object, event.opcode), (CHOICE, REFUSED));
    }

    /// The compositor's protocol error ends the request, as an event
    /// larger than the request's buffer does.
    #[test]
    fn a_protocol_error_or_an_oversized_event_ends_the_request() {
        let (mut connection, mut peer) = pair();
        let mut error = Builder::new();
        error.u32(MANAGER);
        error.u32(3);
        error.string("outside its bounds").unwrap();
        peer.send(DISPLAY, 0, error);
        assert!(connection.await_answer().is_err());
        let (mut connection, mut peer) = pair();
        let mut large = Builder::new();
        large.string(&"x".repeat(RECEIVE_BYTES)).unwrap();
        peer.send(CHOICE, CHOSEN, large);
        assert!(connection.await_answer().is_err());
    }
}
