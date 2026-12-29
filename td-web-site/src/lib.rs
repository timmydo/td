//! Serial, fixed-viewport content tasks for the host prototype.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod control;

use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_draw::TextFamily;
use td_js::{EngineOptions, Host, StrView};
use td_js_web::content::{Error, Frame, Message, Packet};
use td_js_web::{PageHost, Session};
use td_page::fonts::Measure;
use td_page::page::{Laid, Want};
use td_page::paint::{self, stream};
use td_page::tree::Tree;
use td_page::view::{Pane, View};

// Restrict even a host that opts into richer bindings elsewhere.
struct Local<'a>(&'a mut dyn PageHost, &'a AtomicBool);
impl Host for Local<'_> {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn random_u64(&mut self) -> u64 {
        self.0.random_u64()
    }
    fn wall_time_ms(&mut self) -> i64 {
        self.0.wall_time_ms()
    }
    fn now(&mut self) -> u64 {
        self.0.now()
    }
    fn deadline(&self) -> Option<u64> {
        self.0.deadline()
    }
    fn cancelled(&self) -> bool {
        self.1.load(Ordering::SeqCst) || self.0.cancelled()
    }
}
impl PageHost for Local<'_> {
    fn task_phase(&mut self, phase: td_js_web::TaskPhase) {
        self.0.task_phase(phase)
    }
}
impl Local<'_> {
    fn expired(&mut self) -> bool {
        self.cancelled() || self.deadline().is_some_and(|when| self.now() >= when)
    }
}

struct Document {
    id: u64,
    request: u64,
    bytes: usize,
    budget: Budget,
    session: Session,
    display: Option<BudgetShared<Laid>>,
}

impl Document {
    fn run(
        &mut self,
        message: Message<'_>,
        pane: Pane,
        host: &mut Local<'_>,
    ) -> Option<Message<'static>> {
        let mut metrics =
            Measure::from_data(None, Default::default(), TextFamily::Sans, &self.budget);
        let prevented = match message {
            Message::Load { .. } => false,
            Message::Timer => {
                self.session.run_due_timer(host).ok()?;
                false
            }
            Message::Click { x, y } => {
                let laid = self.display.as_deref()?;
                metrics.follow(laid);
                if let Some(node) =
                    View::default().node_at(laid, &mut metrics, &pane, i64::from(x), i64::from(y))
                {
                    self.session.click(host, node).ok()?
                } else {
                    false
                }
            }
            _ => return None,
        };
        let dirty = self.display.is_none() || self.session.dirty();
        if dirty {
            if host.expired() {
                return None;
            }
            let previous = self.display.as_ref().map(|page| page.tree().document());
            let snapshot = self.session.snapshot_over(&self.budget, previous).ok()?;
            if host.expired() {
                return None;
            }
            self.display = None;
            let tree = Tree::from_snapshot(snapshot, &self.budget).ok()?;
            if host.expired() {
                return None;
            }
            let want = Want {
                width: pane.width() as f64,
                height: pane.height() as f64,
                scale: 1,
                zoom: Default::default(),
                body: TextFamily::Sans,
                styles: true,
                dark: false,
                pictures: 0,
            };
            self.display = Some(
                td_page::pipeline::measure_layout(
                    &BudgetShared::new(&self.budget, tree).ok()?,
                    self.bytes,
                    None,
                    want,
                    &mut metrics,
                    host.1,
                    &self.budget,
                    || host.cancelled(),
                    None,
                )
                .ok()?,
            );
        }
        let wait_ms = self
            .session
            .next_timer_ms()
            .map(|due| due.saturating_sub(host.now()).min(u64::from(u32::MAX)) as u32);
        Some(Message::Done {
            dirty,
            prevented,
            wait_ms,
        })
    }

    fn paint<'a>(
        &self,
        pane: Pane,
        scratch: &mut paint::Scratch,
        output: &'a mut [u8],
    ) -> Option<Message<'a>> {
        let mut metrics =
            Measure::from_data(None, Default::default(), TextFamily::Sans, &self.budget);
        let mut encoder = stream::Encoder::new(output, self.request).ok()?;
        let result = paint::paint(
            self.display.as_deref()?,
            &mut metrics,
            &pane.frame(0, 0),
            pane.rect,
            &paint::Marks::default(),
            scratch,
            &mut |d| encoder.draw(d),
        );
        if result.cut {
            return None;
        }
        Some(Message::Painted(encoder.finish().ok()?))
    }
}

/// One child, backed by a caller-supplied root. No external sources,
/// window actions, shared storage or network grants.
pub struct Site {
    documents: BudgetVec<Document>,
    scratch: paint::Scratch,
    address: Option<(bool, BudgetString)>,
    slots: usize,
    last_load: u64,
    per_document: usize,
    pane: Pane,
}

impl Site {
    /// The prototype accepts an unscrolled unit-scale pane only.
    pub fn new(
        memory: &Budget,
        slots: usize,
        per_document: usize,
        pane: Pane,
    ) -> Result<Self, Error> {
        if !(1..=32).contains(&slots)
            || per_document == 0
            || pane.scale != 1
            || pane.zoom != Default::default()
            || pane.inset != 0
            || pane.rect.x != 0
            || pane.rect.y != 0
            || !(128..=8192).contains(&pane.width())
            || !(1..=8192).contains(&pane.height())
        {
            return Err(Error::Limit);
        }
        let mut scratch = paint::Scratch::new_empty();
        paint::reserve(&mut scratch, memory)?;
        Ok(Self {
            scratch,
            documents: td_alloc::BudgetVec::with_capacity(memory, slots)?,
            address: None,
            slots,
            last_load: 0,
            per_document,
            pane,
        })
    }

    fn load(
        &mut self,
        id: u64,
        url: &str,
        markup: &str,
        host: &mut Local<'_>,
    ) -> Result<bool, Error> {
        if id <= self.last_load {
            return Err(Error::Stale);
        }
        self.last_load = id;
        let url_info =
            td_js_web::address::parse(self.documents.budget(), url).map_err(|e| match e {
                td_url::AddressError::Storage => Error::Memory,
                _ => Error::Format,
            })?;
        let name = url_info.destination.host.as_str();
        match &self.address {
            Some((secure, old)) if url_info.https != *secure || name != old.as_str() => {
                return Err(Error::Direction)
            }
            None => {
                self.address = Some((
                    url_info.https,
                    BudgetString::copy(self.documents.budget(), name)?,
                ))
            }
            _ => {}
        }
        if self.documents.len() == self.slots || host.expired() {
            return Ok(false);
        }
        let Ok(budget) = self.documents.budget().child(self.per_document) else {
            return Ok(false);
        };
        let Ok(Some(prepared)) = Session::prepare_scripts(markup, &budget, host, false, url) else {
            return Ok(false);
        };
        let options = EngineOptions {
            hash_key: [host.random_u64(), host.random_u64()],
            print: false,
            stress: false,
            verify: false,
        };
        let Ok(session) = prepared.start(options, host) else {
            return Ok(false);
        };
        Ok(self
            .documents
            .push_within_capacity(Document {
                id,
                request: id,
                bytes: markup.len(),
                budget,
                session,
                display: None,
            })
            .is_ok())
    }

    /// Pass commands in wire order, with a host providing cancellation,
    /// deadlines, a site clock and fresh entropy. Discard this channel
    /// on an error. A Failed reply discards only the named document.
    pub fn handle<'a>(
        &mut self,
        frame: Frame<'_>,
        host: &mut dyn PageHost,
        cancel: &AtomicBool,
        output: &'a mut [u8],
    ) -> Result<Option<Packet<'a>>, Error> {
        if frame.document == 0 || frame.request == 0 {
            return Err(Error::Format);
        }
        let reply = |message| {
            Frame {
                document: frame.document,
                request: frame.request,
                message,
            }
            .encode()
            .map(Some)
        };
        let host = &mut Local(host, cancel);
        let find = |d: &Document| d.id == frame.document;
        let loading = match frame.message {
            Message::Load { url, markup } => {
                frame.encode()?;
                if frame.request != frame.document {
                    return Err(Error::Format);
                }
                if !self.load(frame.document, url, markup, host)? {
                    return reply(Message::Failed);
                }
                true
            }
            Message::Stop | Message::Release => {
                if frame.document > self.last_load || frame.request < frame.document {
                    return Err(Error::Stale);
                }
                // A release can follow Stop or a failed task.
                if let Some(i) = self.documents.iter().position(find) {
                    if self
                        .documents
                        .get(i)
                        .is_none_or(|d| d.request != frame.request)
                    {
                        return Err(Error::Stale);
                    }
                    self.documents.remove(i);
                }
                return Ok(None);
            }
            Message::Click { .. } | Message::Timer | Message::Paint => false,
            _ => return Err(Error::Direction),
        };
        let i = self.documents.iter().position(find).ok_or(Error::Stale)?;
        let doc = self.documents.get_mut(i).ok_or(Error::Stale)?;
        if !loading && frame.request <= doc.request {
            return Err(Error::Stale);
        }
        doc.request = frame.request;
        let message = if host.expired() {
            None
        } else if frame.message == Message::Paint {
            doc.paint(self.pane, &mut self.scratch, output)
        } else {
            doc.run(frame.message, self.pane, host)
        };
        if let Some(message) = message.filter(|_| !host.expired()) {
            reply(message)
        } else {
            self.documents.remove(i);
            reply(Message::Failed)
        }
    }
}
