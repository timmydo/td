//! The control thread can interrupt a queued or running command.
//! A single lock covers the queue, its transitions and reply order.
//! Never hold that lock while running or laying out a page.
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use td_alloc::{Budget, BudgetVec};
use td_js_web::content::{Error, Frame, FromPeer, Header, Message, Packet, HEADER};
use td_js_web::TaskPhase;

/// Shared with the host on the content thread.
#[derive(Default)]
pub struct Activity {
    cancelled: AtomicBool,
    started: AtomicU64,
}

impl Activity {
    /// Forward each task phase with milliseconds on the site clock.
    pub fn phase(&self, phase: TaskPhase, now: u64) {
        match phase {
            TaskPhase::Started => self.started.store(now.saturating_add(1), SeqCst),
            TaskPhase::Suspended => {}
            TaskPhase::Finished => self.started.store(0, SeqCst),
        }
    }
    /// Pass the same flag to Site::handle for mid-layout cancellation.
    pub fn flag(&self) -> &AtomicBool {
        &self.cancelled
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(SeqCst)
    }
}

pub struct Command {
    header: Header,
    body: BudgetVec<u8>,
    cancelled: bool,
}

impl Command {
    pub fn new(memory: &Budget, bytes: &[u8; HEADER]) -> Result<Self, Error> {
        let header = Header::parse(bytes, FromPeer::Window)?;
        let body = td_alloc::BudgetVec::filled(memory, header.body_len(), 0)?;
        Ok(Self {
            header,
            body,
            cancelled: false,
        })
    }
    /// Read this exact body before submission.
    pub fn body(&mut self) -> &mut [u8] {
        &mut self.body
    }
    pub fn frame(&self) -> Result<Frame<'_>, Error> {
        self.header.decode(&self.body)
    }
    fn matches(&self, other: Header) -> bool {
        self.header.document() == other.document() && self.header.request() == other.request()
    }
}

pub struct Control<'a> {
    activity: &'a Activity,
    pending: BudgetVec<Command>,
    active: Option<Header>,
    warned: bool,
    limit: usize,
    closed: bool,
}

impl<'a> Control<'a> {
    /// Bound queued messages separately from the shared byte budget.
    pub fn new(memory: &Budget, limit: usize, activity: &'a Activity) -> Result<Self, Error> {
        if !(1..=128).contains(&limit) {
            return Err(Error::Limit);
        }
        Ok(Self {
            activity,
            pending: td_alloc::BudgetVec::with_capacity(memory, limit)?,
            active: None,
            warned: false,
            limit,
            closed: false,
        })
    }
    /// The reader closes the channel on error, including queue overflow.
    pub fn submit(&mut self, command: Command) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Stale);
        }
        if self.pending.len() == self.limit {
            return Err(Error::Limit);
        }
        if matches!(command.frame()?.message, Message::Stop | Message::Release) {
            if self.active.is_some_and(|h| command.matches(h)) {
                self.activity.cancelled.store(true, SeqCst);
            }
            for queued in self
                .pending
                .iter_mut()
                .filter(|q| q.matches(command.header))
            {
                queued.cancelled = true;
            }
        }
        self.pending
            .push_within_capacity(command)
            .map_err(|_| Error::Limit)
    }
    /// A stopped command still runs with cancellation set, so its request
    /// number and any following Stop or Release stay in wire order.
    pub fn take(&mut self) -> Option<Command> {
        if self.closed || self.active.is_some() {
            return None;
        }
        let command = self.pending.remove(0)?;
        self.activity.cancelled.store(command.cancelled, SeqCst);
        self.activity.started.store(0, SeqCst);
        self.active = Some(command.header);
        self.warned = false;
        Some(command)
    }
    /// A single warning per request across all tasks and fuel slices.
    /// The caller serializes this packet with completion replies.
    pub fn warning(&mut self, now: u64, threshold: u64) -> Result<Option<Packet<'static>>, Error> {
        let Some(active) = self.active else {
            return Ok(None);
        };
        if self.warned || self.closed || self.activity.cancelled() {
            return Ok(None);
        }
        let Some(start) = self.activity.started.load(SeqCst).checked_sub(1) else {
            return Ok(None);
        };
        if now.saturating_sub(start) < threshold {
            return Ok(None);
        }
        let packet = Frame {
            document: active.document(),
            request: active.request(),
            message: Message::Slow,
        }
        .encode()?;
        self.warned = true;
        Ok(Some(packet))
    }
    /// Return true if a reply is still wanted. Send before unlocking.
    pub fn finish(&mut self, command: &Command) -> Result<bool, Error> {
        if self.active != Some(command.header) {
            return Err(Error::Stale);
        }
        self.active = None;
        self.activity.started.store(0, SeqCst);
        Ok(!self.closed && !self.activity.cancelled())
    }
    pub fn close(&mut self) {
        self.closed = true;
        self.activity.cancelled.store(true, SeqCst);
        self.pending.clear();
    }
    pub fn closed(&self) -> bool {
        self.closed
    }
}
