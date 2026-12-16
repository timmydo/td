//! Single reader on the original thread so Stop interrupts running JS
//! even when the realm isn't in a binding or making a host call.
use super::{
    frame::{self, Header, Key, Kind},
    AtomicBool, Budget, BudgetVec, Instant, Ordering, MAX_BODY, SITE_BYTES,
};
use std::io::{Read, Write};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const STACK: usize = 8 << 20;
const PULSE: Duration = Duration::from_millis(500);

pub trait Handler {
    fn call(
        &mut self,
        doc: u64,
        request: &[u8],
        host: &mut ChildHost<'_>,
        reply: &mut BudgetVec<u8>,
    ) -> Option<()>;
    fn release(&mut self, doc: u64);
}

pub struct ChildHost<'a> {
    memory: &'a Budget,
    shared: &'a dyn Relay,
    cancel: &'a AtomicBool,
    serial: u32,
    buffer: Option<BudgetVec<u8>>,
}

impl ChildHost<'_> {
    pub fn budget(&self) -> &Budget {
        self.memory
    }
    pub fn stopped(&self) -> &AtomicBool {
        self.cancel
    }
    pub fn cancelled(&self) -> bool {
        self.stopped().load(Ordering::Acquire)
    }
    pub fn callback(&mut self, request: &[u8]) -> Option<&[u8]> {
        if request.len() > MAX_BODY {
            return None;
        }
        let next = self.serial.checked_add(1)?;
        self.buffer = Some(self.shared.exchange(next, request, self.buffer.take()?)?);
        self.serial = next;
        self.buffer.as_deref()
    }
}

trait Relay: Sync {
    fn exchange(&self, next: u32, request: &[u8], buffer: BudgetVec<u8>) -> Option<BudgetVec<u8>>;
}

impl Relay for Shared<'_> {
    fn exchange(&self, next: u32, request: &[u8], buffer: BudgetVec<u8>) -> Option<BudgetVec<u8>> {
        let mut state = self.state.lock().ok()?;
        if self.cancel.load(Ordering::Acquire) || state.closed {
            return None;
        }
        let key = state.active?;
        state.send(key, Kind::Callback(next), request)?;
        state.waiting = Some((next, buffer));
        loop {
            if state.closed || self.cancel.load(Ordering::Acquire) {
                state.answer = None;
                state.waiting = None;
                return None;
            }
            if let Some(bytes) = state.answer.take() {
                return Some(bytes);
            }
            state = self.ready.wait(state).ok()?;
        }
    }
}

struct Shared<'a> {
    state: Mutex<State<'a>>,
    ready: Condvar,
    cancel: AtomicBool,
}

struct State<'a> {
    writer: &'a mut (dyn Write + Send),
    active: Option<Key>,
    last: Option<Key>,
    job: Option<(Header, BudgetVec<u8>)>,
    waiting: Option<(u32, BudgetVec<u8>)>,
    answer: Option<BudgetVec<u8>>,
    closed: bool,
    pulse: Instant,
}

impl State<'_> {
    fn send(&mut self, key: Key, kind: Kind, bytes: &[u8]) -> Option<()> {
        let sent = frame::send(self.writer, key, kind, bytes, || true);
        self.closed = sent.is_none();
        self.pulse = Instant::now();
        sent
    }
}

impl Shared<'_> {
    fn poll(&self) -> Option<()> {
        let mut state = self.state.lock().ok()?;
        if state.closed {
            return None;
        }
        if let Some(key) = state.active {
            if state.waiting.is_none() && state.pulse.elapsed() >= PULSE {
                state.send(key, Kind::Pulse, &[])?;
            }
        }
        Some(())
    }

    fn receive(&self, mut reader: impl Read, memory: &Budget) -> Option<()> {
        loop {
            let head = frame::header(&mut reader, |_| self.poll())?;
            let start = Instant::now();
            let mut state = self.state.lock().ok()?;
            if state.closed {
                return None;
            }
            let mut bytes = match head.kind {
                Kind::Stop if state.last == Some(head.key) => {
                    self.cancel.store(true, Ordering::Release);
                    self.ready.notify_one();
                    continue;
                }
                Kind::Release | Kind::Call
                    if state.active.is_none()
                        && state.last.is_none_or(|last| last.serial < head.key.serial) =>
                {
                    BudgetVec::new(memory).ok()?
                }
                Kind::Answer(n) if state.active == Some(head.key) => {
                    let (expected, buffer) = state.waiting.take()?;
                    if expected != n {
                        return None;
                    }
                    buffer
                }
                _ => return None,
            };
            // While consuming an answer the worker cannot advance except on shutdown.
            drop(state);
            frame::body(&mut reader, head.len, &mut bytes, |_| {
                (start.elapsed() < frame::FRAME_TIME).then_some(())
            })?;
            let mut state = self.state.lock().ok()?;
            state.pulse = Instant::now();
            if matches!(head.kind, Kind::Answer(_)) {
                state.answer = Some(bytes);
            } else {
                state.active = Some(head.key);
                state.last = state.active;
                state.job = Some((head, bytes));
                self.cancel.store(false, Ordering::Release);
            }
            self.ready.notify_one();
        }
    }

    fn run(&self, memory: &Budget, mut handler: impl Handler) -> Option<()> {
        loop {
            let mut state = self.state.lock().ok()?;
            let (head, bytes) = loop {
                if state.closed {
                    return None;
                }
                if let Some(job) = state.job.take() {
                    break job;
                }
                state = self.ready.wait(state).ok()?;
            };
            drop(state);
            let mut reply = BudgetVec::new(memory).ok()?;
            let mut kind = Kind::Released;
            if head.kind == Kind::Release {
                handler.release(head.key.doc);
            } else {
                let mut host = ChildHost {
                    memory,
                    shared: self,
                    cancel: &self.cancel,
                    serial: 0,
                    buffer: Some(BudgetVec::new(memory).ok()?),
                };
                kind = if !host.cancelled()
                    && handler
                        .call(head.key.doc, &bytes, &mut host, &mut reply)
                        .is_some()
                    && reply.len() <= MAX_BODY
                {
                    Kind::Done
                } else {
                    Kind::Failed
                };
            }
            drop(bytes);
            let mut state = self.state.lock().ok()?;
            if state.closed {
                return None;
            }
            if kind == Kind::Done && self.cancel.load(Ordering::Acquire) {
                kind = Kind::Failed
            }
            let body = if kind == Kind::Done {
                reply.as_slice()
            } else {
                &[]
            };
            state.send(head.key, kind, body)?;
            state.active = None;
            state.answer = None;
            state.waiting = None;
        }
    }
}

pub fn serve(channel: td_web_content::Channel, handler: impl Handler + Send) -> i32 {
    let (reader, mut writer) = channel.split();
    serve_parts(reader, &mut writer, handler, || std::process::exit(1));
    1
}

struct Running<'a, 'b>(&'a Shared<'b>);
impl Drop for Running<'_, '_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.closed = true
        }
    }
}

pub(super) fn serve_parts(
    reader: impl Read,
    writer: &mut (dyn Write + Send),
    handler: impl Handler + Send,
    on_abort: impl FnOnce(),
) -> Option<()> {
    let memory = Budget::new(SITE_BYTES).ok()?;
    let shared = Shared {
        state: Mutex::new(State {
            writer,
            active: None,
            last: None,
            job: None,
            waiting: None,
            answer: None,
            closed: false,
            pulse: Instant::now(),
        }),
        ready: Condvar::new(),
        cancel: AtomicBool::new(false),
    };
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || {
                let _running = Running(&shared);
                let _ = shared.run(&memory, handler);
            })
            .ok()?;
        let _ = shared.receive(reader, &memory);
        // EOF also covers unexpected parent death. A wedged realm must
        // not leave an orphaned process behind.
        shared.cancel.store(true, Ordering::Release);
        on_abort();
        if let Ok(mut state) = shared.state.lock() {
            state.closed = true
        }
        shared.ready.notify_one();
        std::thread::ScopedJoinHandle::join(worker).ok()
    })
}
