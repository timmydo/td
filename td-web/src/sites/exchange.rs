//! Parent renderer side. A local refusal loses this document. A
//! framing or I/O failure loses the site, including sibling documents.
use super::{
    frame::{self, Key, Kind},
    AtomicBool, Budget, BudgetVec, Buffer, Document, Instant, Ordering, MAX_BODY,
};
use std::io::{Read, Write};
use std::time::Duration;

pub(super) trait Duplex: Read + Write {}
impl<T: Read + Write> Duplex for T {}

const STOP_TIME: Duration = Duration::from_secs(1);

pub(super) fn release(io: &mut dyn Duplex, start: Instant, key: Key) -> Option<()> {
    frame::send(io, key, Kind::Release, &[], || start.elapsed() < STOP_TIME)?;
    loop {
        let head = frame::header(io, |_| (start.elapsed() < STOP_TIME).then_some(()))?;
        if head.key != key {
            return None;
        }
        match head.kind {
            Kind::Pulse => {}
            Kind::Released => return Some(()),
            _ => return None,
        }
    }
}

pub(super) struct Exchange<'a> {
    doc: &'a Document,
    key: Key,
    stopped: &'a AtomicBool,
    stop_at: Option<Instant>,
    notified: bool,
    started: Instant,
}

impl<'a> Exchange<'a> {
    pub(super) fn new(doc: &'a Document, serial: u64, stopped: &'a AtomicBool) -> Self {
        Self {
            doc,
            key: Key {
                doc: doc.0.entry.id,
                serial,
            },
            stopped,
            stop_at: None,
            notified: false,
            started: Instant::now(),
        }
    }

    fn cancelled(&mut self) -> bool {
        if self.stopped.load(Ordering::Acquire) || !self.doc.alive() {
            self.stop_at.get_or_insert_with(Instant::now);
        }
        self.stop_at.is_some()
    }

    fn within_grace(&mut self) -> bool {
        !self.cancelled() || self.stop_at.is_some_and(|at| at.elapsed() < STOP_TIME)
    }

    fn poll(&mut self, io: &mut dyn Duplex) -> Option<()> {
        if !self.within_grace() || self.started.elapsed() >= frame::FRAME_TIME {
            return None;
        }
        if self.stop_at.is_some() && !self.notified {
            frame::send(io, self.key, Kind::Stop, &[], || self.within_grace())?;
            self.notified = true;
        }
        Some(())
    }

    pub(super) fn call(
        mut self,
        io: &mut dyn Duplex,
        request: &[u8],
        memory: &Budget,
        mut callback: impl FnMut(&[u8], &mut BudgetVec<u8>) -> Option<()>,
    ) -> Option<Option<Buffer<u8>>> {
        let mut bytes = BudgetVec::new(memory).ok()?;
        let mut reply = BudgetVec::new(memory).ok()?;
        let mut serial = 0u32;
        if self.cancelled() {
            return Some(None);
        }
        frame::send(io, self.key, Kind::Call, request, || self.within_grace())?;
        self.doc.0.entry.started.store(true, Ordering::Release);
        loop {
            self.started = Instant::now();
            let head = frame::header(io, |io| self.poll(io))?;
            if head.key != self.key {
                return None;
            }
            match head.kind {
                Kind::Pulse => continue,
                Kind::Failed => return Some(None),
                Kind::Done => {
                    drop(reply);
                    if self.cancelled() {
                        frame::discard(io, head.len, |io| self.poll(io))?;
                        return Some(None);
                    }
                    if bytes.capacity() > head.len {
                        bytes = BudgetVec::new(memory).ok()?;
                    }
                    frame::body(io, head.len, &mut bytes, |io| self.poll(io))?;
                    return Some((!self.cancelled()).then(|| bytes.freeze()));
                }
                Kind::Callback(n) if n == serial.checked_add(1)? => {
                    serial = n;
                    if self.cancelled() {
                        frame::discard(io, head.len, |io| self.poll(io))?;
                        continue;
                    }
                    frame::body(io, head.len, &mut bytes, |io| self.poll(io))?;
                    if self.cancelled() {
                        continue;
                    }
                    reply.clear();
                    if callback(&bytes, &mut reply).is_none() || reply.len() > MAX_BODY {
                        self.stop_at.get_or_insert_with(Instant::now);
                    }
                    if !self.cancelled() {
                        frame::send(io, self.key, Kind::Answer(n), &reply, || {
                            self.within_grace()
                        })?;
                    }
                }
                _ => return None,
            }
        }
    }
}
