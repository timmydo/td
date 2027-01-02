//! One script GET can keep its original worker and slot after headers.
//! The renderer asks for one data frame at a time without waiting for I/O.
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetShared, Buffer};
use td_js_web::{FetchReply, FetchTicket, PageHost, Storage, StoredSession};

pub(super) struct Feed {
    ticket: FetchTicket,
    deadline: Instant,
    started: Instant,
    last: AtomicU64,
    attached: AtomicBool,
    stopped: AtomicBool,
    ready: AtomicBool,
    finished: AtomicBool,
    frame: Mutex<Option<Buffer<u8>>>,
}

struct Worker<'a>(&'a Feed);
impl Drop for Worker<'_> {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Release);
    }
}

impl Feed {
    pub(super) fn new(
        ticket: &FetchTicket,
        deadline: Instant,
        budget: &Budget,
    ) -> Option<BudgetShared<Self>> {
        BudgetShared::new(
            budget,
            Self {
                ticket: ticket.try_clone().ok()?,
                deadline,
                started: Instant::now(),
                last: AtomicU64::new(0),
                attached: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                frame: Mutex::default(),
            },
        )
        .ok()
    }

    pub(super) fn cancelled(&self) -> bool {
        self.ticket.cancelled() || self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn run(
        &self,
        mut body: td_fetch_client::Download,
        abandoned: &AtomicBool,
        budget: &Budget,
    ) {
        let _worker = Worker(self);
        let gone = || {
            self.cancelled()
                || (abandoned.load(Ordering::Acquire) && !self.attached.load(Ordering::Acquire))
                || Instant::now() >= self.deadline
        };
        let mut scratch = [0; td_fetch_client::Download::FRAME_CAPACITY];
        // Status-only polling never asks for a frame. Recognize an empty
        // stream promptly, holding any first data in scratch until pulled.
        let Ok(first) = body.pull(&mut scratch, &gone) else {
            return;
        };
        let mut initial = Some(first);
        while !gone() {
            if self.ready.load(Ordering::Acquire)
                || (initial != Some(0) && !self.ticket.wants_chunk())
            {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let n = match initial.take() {
                Some(n) => n,
                None => {
                    let Ok(n) = body.pull_available(&mut scratch, &gone) else {
                        break;
                    };
                    n
                }
            };
            let Some(bytes) = scratch.get(..n) else { break };
            let Ok(frame) = Buffer::copy(budget, bytes) else {
                break;
            };
            let Ok(mut mail) = self.frame.lock() else {
                break;
            };
            *mail = Some(frame);
            drop(mail);
            self.last
                .store(self.started.elapsed().as_millis() as u64, Ordering::Release);
            self.ready.store(true, Ordering::Release);
            if n == 0 {
                break;
            }
        }
    }
}

#[derive(Default)]
pub struct Downloads {
    feeds: [Option<BudgetShared<Feed>>; super::SCRIPT_SLOTS],
    next: usize,
}

impl Downloads {
    pub fn try_clone(&self) -> Option<Self> {
        let mut out = Self {
            next: self.next,
            ..Self::default()
        };
        for (slot, feed) in out.feeds.iter_mut().zip(&self.feeds) {
            if let Some(feed) = feed {
                *slot = Some(feed.try_clone().ok()?);
            }
        }
        Some(out)
    }

    pub(super) fn attach(&mut self, feed: &BudgetShared<Feed>) -> Option<()> {
        self.refresh();
        let slot = self.feeds.iter_mut().find(|f| f.is_none())?;
        *slot = Some(feed.try_clone().ok()?);
        feed.attached.store(true, Ordering::Release);
        Some(())
    }

    pub fn refresh(&mut self) {
        for slot in &mut self.feeds {
            if slot.as_ref().is_some_and(|feed| feed.ticket.cancelled()) {
                *slot = None;
            }
        }
    }

    /// Poll promptly through a burst, backing off while the origin is quiet.
    pub fn recent(&self) -> bool {
        self.feeds.iter().flatten().any(|f| {
            let age = (f.started.elapsed().as_millis() as u64)
                .saturating_sub(f.last.load(Ordering::Acquire));
            age < 100
        })
    }

    pub fn active(&self) -> bool {
        self.feeds.iter().any(Option::is_some)
    }

    pub fn cancel(&self) {
        for feed in self.feeds.iter().flatten() {
            feed.stopped.store(true, Ordering::Release);
        }
    }

    pub fn poll(&self) -> Option<usize> {
        for i in 0..self.feeds.len() {
            let index = (self.next + i) % self.feeds.len();
            if self.feeds.get(index)?.as_ref().is_some_and(|feed| {
                feed.finished.load(Ordering::Acquire) || feed.ready.load(Ordering::Acquire)
            }) {
                return Some(index);
            }
        }
        None
    }

    pub fn deliver(
        &mut self,
        index: usize,
        session: &mut StoredSession,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Option<bool> {
        let feed = self.feeds.get(index)?.as_ref()?;
        self.next = (index + 1) % self.feeds.len();
        let frame = feed.frame.try_lock().ok()?.take();
        let reply = match &frame {
            Some(frame) if !feed.stopped.load(Ordering::Acquire) => FetchReply::Chunk(frame),
            _ => FetchReply::NetworkError,
        };
        session
            .deliver_reply(storage, host, &feed.ticket, reply)
            .ok()?;
        // The task consumed the old pull and may have requested another.
        feed.ready.store(false, Ordering::Release);
        Some(false)
    }
}
