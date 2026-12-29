//! Four dedicated workers across the window. Only a displayed script
//! starts a worker. Only a render task touches its session's queue.
use super::{
    blocking, fetch, fetch_thread, Blocking, BudgetShared, Counts, Kind, Screen, Slots, Tally, Url,
    TICK,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use td_alloc::Buffer;
use td_fetch_client::{SocketMessage, WebSocket};
use td_js_web::{PageHost, SocketEvent, SocketRequest, SocketWrite, Storage, StoredSession};

pub(crate) const LIMIT: usize = td_js_web::MAX_SOCKETS;
pub(crate) const STACK: usize = 256 << 10;
const OPEN: Duration = Duration::from_secs(30);
const CLOSE: Duration = Duration::from_secs(5);
const MAX: usize = 1 << 20;

struct Slot(BudgetShared<Counts>);

impl Slot {
    fn take(slots: &Slots) -> Option<Self> {
        let counts = slots.0.try_clone().ok()?;
        counts
            .sockets
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < LIMIT).then_some(n + 1)
            })
            .ok()?;
        Some(Self(counts))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.sockets.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Incoming {
    Open,
    Text(usize),
    Bytes(usize),
    Closed(u16, usize),
}

impl Incoming {
    fn event<'a>(&self, buffer: &'a [u8]) -> Option<SocketEvent<'a>> {
        let text = |n| std::str::from_utf8(buffer.get(..n)?).ok();
        Some(match self {
            Self::Open => SocketEvent::Open,
            Self::Text(n) => SocketEvent::Text(text(*n)?),
            Self::Bytes(n) => SocketEvent::Bytes(buffer.get(..*n)?),
            Self::Closed(code, n) => SocketEvent::Closed {
                code: *code,
                reason: text(*n)?,
            },
        })
    }
}

#[derive(Default)]
struct Mail {
    opened: bool,
    incoming: Option<(Incoming, Buffer<u8>)>,
    close: Option<(Incoming, Buffer<u8>)>,
    spare: Option<Buffer<u8>>,
    write: Option<SocketWrite>,
    writing: bool,
}

pub struct Connection {
    request: SocketRequest,
    started: AtomicBool,
    stopped: AtomicBool,
    finished: AtomicBool,
    ready: AtomicBool,
    blocked: AtomicBool,
    mail: Mutex<Mail>,
}

// Publish failure even on spawn refusal or unwind.
struct Worker(BudgetShared<Connection>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Release);
    }
}

impl Connection {
    fn new(request: SocketRequest) -> Option<BudgetShared<Self>> {
        let budget = request.url.budget().try_clone().ok()?;
        BudgetShared::new(
            &budget,
            Self {
                request,
                started: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                blocked: AtomicBool::new(false),
                mail: Mutex::default(),
            },
        )
        .ok()
    }

    pub fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.request.ticket.cancelled()
    }

    fn pending(&self) -> bool {
        self.finished.load(Ordering::Acquire)
            || if self.cancelled() {
                !self.started.load(Ordering::Relaxed)
            } else {
                self.ready.load(Ordering::Acquire)
            }
    }

    fn spawn(
        this: &BudgetShared<Self>,
        slots: &Slots,
        page: Option<&Url>,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
    ) -> Option<()> {
        let slot = Slot::take(slots)?;
        let budget = this.budget();
        let page = blocking::page_text(page?, budget).ok()?;
        let blocking = blocking.try_clone().ok()?;
        let tally = tally?.try_clone().ok()?;
        let fetcher = Arc::clone(fetcher);
        let worker = Worker(this.try_clone().ok()?);
        fetch_thread(budget, "td-web WebSocket")
            .stack_size(STACK)
            .spawn(move || {
                // Drop the slot before publishing completion, including
                // on unwind. A close handler can reconnect immediately.
                let worker = worker;
                let _slot = slot;
                let Ok(doc) = crate::address::parse(page.budget(), &page) else {
                    return;
                };
                let link = &worker.0;
                let target = link.request.url.as_str();
                let screen = Screen::subresource(
                    &blocking,
                    Some(&tally),
                    Kind::WebSocket,
                    &page,
                    &doc.destination.host,
                );
                if !allowed(&doc, target) || link.cancelled() {
                    return;
                }
                if screen.blocks_text(target).is_some() {
                    link.blocked.store(true, Ordering::Release);
                } else if !link.cancelled() {
                    let Ok(origin) = td_alloc::BudgetString::copy(page.budget(), doc.origin())
                    else {
                        return;
                    };
                    drop((doc, page));
                    fetcher.socket(link, &origin);
                }
            })
            .ok()?;
        Some(())
    }

    pub fn url(&self) -> &str {
        self.request.url.as_str()
    }

    pub fn connect(&self, origin: &str) {
        if let Ok(socket) = WebSocket::connect_with(self.url(), origin, OPEN, || self.cancelled()) {
            let _ = self.relay(socket);
        }
    }

    fn publish(&self, event: Incoming, buffer: Buffer<u8>) -> Option<()> {
        let mut mail = self.mail.lock().ok()?;
        mail.incoming = Some((event, buffer));
        self.ready.store(true, Ordering::Release);
        Some(())
    }

    // One receive buffer is lent to the renderer for a whole event.
    // Partial reads keep it on the worker between polls.
    pub fn relay(&self, mut socket: impl Wire) -> Option<()> {
        self.publish(
            Incoming::Open,
            Buffer::filled(self.request.url.budget(), MAX, 0).ok()?,
        )?;
        let mut until = None;
        let mut buffer = None;
        while !self.cancelled() && until.is_none_or(|t| Instant::now() < t) {
            let write = {
                let mut mail = self.mail.lock().ok()?;
                if buffer.is_none() {
                    buffer = mail.spare.take()
                }
                mail.write.take()
            };
            if let Some(write) = write {
                let msg = match &write {
                    SocketWrite::Text(t) => SocketMessage::Text(t),
                    SocketWrite::Bytes(b) => SocketMessage::Bytes(b),
                    SocketWrite::Close { code, reason } => {
                        until = Some(Instant::now() + CLOSE);
                        SocketMessage::Close {
                            code: *code,
                            reason,
                        }
                    }
                };
                socket.send(msg, self)?;
                if until.is_none() {
                    let mut mail = self.mail.lock().ok()?;
                    mail.writing = false;
                    self.ready.store(true, Ordering::Release);
                }
            }
            let Some(out) = buffer.as_mut() else {
                std::thread::sleep(TICK);
                continue;
            };
            let event = match socket.receive(out)? {
                None => continue,
                Some(SocketMessage::Text(s)) => Incoming::Text(s.len()),
                Some(SocketMessage::Bytes(b)) => Incoming::Bytes(b.len()),
                Some(SocketMessage::Close { code, reason }) => {
                    let text = Buffer::copy(self.request.url.budget(), reason.as_bytes()).ok()?;
                    // The renderer can see this only after slot release.
                    self.mail.lock().ok()?.close =
                        Some((Incoming::Closed(code.unwrap_or(1005), text.len()), text));
                    return Some(());
                }
            };
            self.publish(event, buffer.take()?)?;
        }
        None
    }

    fn write(&self, session: &mut StoredSession) -> Option<()> {
        let mut mail = self.mail.lock().ok()?;
        if mail.incoming.is_none() {
            self.ready.store(false, Ordering::Release);
        }
        if !self.cancelled() && !self.finished.load(Ordering::Acquire) && !mail.writing {
            if let Some(next) = session.take_socket_write(&self.request.ticket) {
                if mail.opened {
                    mail.write = Some(next);
                    mail.writing = true;
                } else {
                    // Only close is legal during handshake.
                    self.stopped.store(true, Ordering::Release);
                }
            }
        }
        Some(())
    }

    fn deliver(
        &self,
        session: &mut StoredSession,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Option<bool> {
        let finished = self.finished.load(Ordering::Acquire);
        let incoming = {
            let mut mail = self.mail.lock().ok()?;
            if finished {
                mail.close.take().or_else(|| mail.incoming.take())
            } else {
                mail.incoming.take()
            }
        };
        let event = if self.cancelled() {
            SocketEvent::Failed
        } else if let Some((event, buffer)) = &incoming {
            event.event(buffer)?
        } else if finished {
            SocketEvent::Failed
        } else {
            return Some(false); // A write drained.
        };
        let open = matches!(event, SocketEvent::Open);
        session
            .deliver_socket(storage, host, &self.request.ticket, event)
            .ok()?;
        if let Some((_, buffer)) = incoming {
            let mut mail = self.mail.lock().ok()?;
            mail.opened |= open;
            mail.spare = Some(buffer);
        }
        Some(false)
    }
}

fn allowed(doc: &Url, target: &str) -> bool {
    doc.https
        && target.len() <= crate::address::MAX_URL
        && !target
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'#' | b'\\'))
        && doc
            .origin()
            .strip_prefix("https:")
            .is_some_and(|authority| {
                target
                    .strip_prefix("wss:")
                    .and_then(|url| url.strip_prefix(authority))
                    .is_some_and(|path| path.starts_with('/'))
            })
}

pub trait Wire {
    fn send(&mut self, msg: SocketMessage<'_>, link: &Connection) -> Option<()>;
    fn receive<'a>(&mut self, out: &'a mut [u8]) -> Option<Option<SocketMessage<'a>>>;
}
impl Wire for WebSocket {
    fn send(&mut self, msg: SocketMessage<'_>, link: &Connection) -> Option<()> {
        self.send_with(msg, || link.cancelled()).ok()
    }
    fn receive<'a>(&mut self, out: &'a mut [u8]) -> Option<Option<SocketMessage<'a>>> {
        self.receive(out, TICK).ok()
    }
}

#[derive(Default)]
pub struct Sockets {
    channels: [Option<BudgetShared<Connection>>; LIMIT],
    next: usize,
}

impl Sockets {
    pub fn active(&self) -> bool {
        self.channels.iter().any(Option::is_some)
    }

    pub fn cancel(&self) {
        for link in self.channels.iter().flatten() {
            link.stopped.store(true, Ordering::Release);
        }
    }

    pub fn try_clone(&self) -> Option<Self> {
        let mut next = Self {
            next: self.next,
            ..Self::default()
        };
        for (old, new) in self.channels.iter().zip(&mut next.channels) {
            *new = old.as_ref().map(BudgetShared::try_clone).transpose().ok()?;
        }
        Some(next)
    }

    pub fn refresh(&mut self, session: &mut StoredSession) -> Option<()> {
        for place in &mut self.channels {
            if place.as_ref().is_some_and(|s| s.request.ticket.cancelled()) {
                *place = None;
            }
            if place.is_none() {
                if let Some(request) = session.take_socket() {
                    *place = Some(Connection::new(request)?);
                }
            }
            if let Some(link) = place {
                link.write(session)?;
            }
        }
        Some(())
    }

    pub fn poll(
        &mut self,
        slots: &Slots,
        page: Option<&Url>,
        fetcher: &fetch::Shared,
        blocking: &Blocking,
        tally: Option<&Tally>,
    ) -> Option<usize> {
        for link in self.channels.iter().flatten() {
            if !link.cancelled()
                && !link.started.swap(true, Ordering::Relaxed)
                && Connection::spawn(link, slots, page, fetcher, blocking, tally).is_none()
            {
                link.finished.store(true, Ordering::Release);
            }
        }
        (0..LIMIT).map(|i| (i + self.next) % LIMIT).find(|i| {
            self.channels
                .get(*i)
                .and_then(Option::as_ref)
                .is_some_and(|link| link.pending())
        })
    }

    pub fn deliver(
        &mut self,
        i: usize,
        session: &mut StoredSession,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Option<bool> {
        let link = self.channels.get(i)?.as_ref()?;
        self.next = (i + 1) % LIMIT;
        link.deliver(session, storage, host)
    }

    pub fn blocked(&self, i: usize) -> bool {
        self.channels
            .get(i)
            .and_then(Option::as_ref)
            .is_some_and(|s| s.blocked.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn worker_address_socket_keeps_only_the_origin() {
        struct Clock;
        impl td_js::Host for Clock {
            fn allow_compile_strings(&self) -> bool {
                false
            }
            fn random_u64(&mut self) -> u64 {
                25
            }
            fn print(&mut self, _: td_js::StrView<'_>) {}
            fn wall_time_ms(&mut self) -> i64 {
                0
            }
            fn now(&mut self) -> u64 {
                0
            }
            fn deadline(&self) -> Option<u64> {
                None
            }
            fn cancelled(&self) -> bool {
                false
            }
        }
        impl PageHost for Clock {}

        struct Probe(std::sync::mpsc::SyncSender<(String, usize)>);
        impl fetch::Fetcher for Probe {
            fn get(&self, _: &str, _: fetch::Ask, _: &str) -> Result<fetch::Reply, String> {
                Err("unexpected GET".into())
            }
            fn socket(&self, link: &Connection, origin: &str) {
                let _ = self
                    .0
                    .send((origin.to_owned(), link.request.url.budget().used()));
            }
        }

        let memory = td_alloc::Budget::new(48 << 20).unwrap();
        let text = format!("https://example.org/?{}", "x".repeat(60 << 10));
        let page = td_js_web::address::parse(&memory, &text).unwrap();
        let mut prepared = td_js_web::Session::prepare_scripts(
            "<script>new WebSocket('wss://example.org/live')</script>",
            &memory,
            &mut Clock,
            false,
            &text,
        )
        .unwrap()
        .unwrap();
        assert!(prepared.enable_sockets().unwrap());
        let options = td_js::EngineOptions {
            hash_key: [5, 8],
            stress: false,
            verify: false,
            print: false,
        };
        let mut session = prepared
            .start_with_fetch(options, &mut Clock, &memory)
            .unwrap();
        let link = Connection::new(session.take_socket().unwrap()).unwrap();
        let slots = Slots::new(&memory).unwrap();
        let blocking = Blocking::new(blocking::Lists::None, &memory).unwrap();
        let tally = Tally::new(&memory).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let fetcher: fetch::Shared = Arc::new(Probe(tx));
        let before = memory.used();
        Connection::spawn(
            &link,
            &slots,
            Some(&page),
            &fetcher,
            &blocking,
            Some(&tally),
        )
        .unwrap();
        let (origin, during) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !link.finished.load(Ordering::Acquire) && Instant::now() < until {
            std::thread::yield_now();
        }
        assert!(link.finished.load(Ordering::Acquire));
        assert_eq!(origin, page.origin());
        assert!(
            during <= before + td_url::MAX_URL,
            "before {before}, during {during}"
        );
        assert_eq!(memory.used(), before);
    }

    #[test]
    fn socket_slots_are_separate_and_release_on_drop() {
        let slots = Slots::new(&td_alloc::Budget::new(1024).unwrap()).unwrap();
        let a = Slot::take(&slots).unwrap();
        let _b = Slot::take(&slots).unwrap();
        let _c = Slot::take(&slots).unwrap();
        let _d = Slot::take(&slots).unwrap();
        assert!(Slot::take(&slots).is_none());
        assert_eq!(slots.out(), 0);
        let _script = slots.take_script().unwrap();
        let _others: [_; 7] = std::array::from_fn(|_| slots.take().unwrap());
        assert_eq!(slots.out(), 8);
        assert!(slots.take().is_none());
        drop(a);
        assert!(Slot::take(&slots).is_some());
    }

    #[test]
    fn recheck_the_complete_authority() {
        let doc = Url::parse("https://example.org:8181/item").unwrap();
        assert!(allowed(&doc, "wss://example.org:8181/item?a=b"));
        let prefix = "wss://example.org:8181/";
        let full = format!(
            "{prefix}{}",
            "a".repeat(crate::address::MAX_URL - prefix.len())
        );
        assert!(allowed(&doc, &full));
        assert!(!allowed(&doc, &format!("{full}x")));
        for url in [
            "wss://example.org:8181/item#fragment",
            "wss://example.org:8181/café",
            "wss://example.org:8181@other.test/item",
            "wss://example.org:81810/item",
            "wss://example.org/item",
            "ws://example.org:8181/item",
        ] {
            assert!(!allowed(&doc, url));
        }
        assert!(!allowed(
            &Url::parse("http://example.org/").unwrap(),
            "wss://example.org/"
        ));
    }
}
