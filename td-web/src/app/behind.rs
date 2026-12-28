//! Only an explicitly opened background GET is started early. It still
//! has exactly one consumer. A parked tab has no script or layout task.
use super::*;

const LIMIT: usize = 2;
const HOLD: usize = fetch::MAX_DOCUMENT as usize + (1 << 20);

type Response = Result<(fetch::Loaded, Option<td_alloc::Charge>, Option<fetch::Tail>), String>;

#[derive(Default)]
pub(super) enum Behind {
    #[default]
    Idle,
    Queued,
    Expired,
    Running(Job),
}

impl Behind {
    pub(super) fn offer_page(&self) -> bool {
        matches!(self, Self::Expired) || matches!(self, Self::Running(job) if job.offer.is_some())
    }

    pub(super) fn discard(&mut self) {
        // Selecting a lost offer must not replay the one-time request.
        *self = match self {
            Self::Expired => Self::Expired,
            Self::Running(job) => {
                job.poll();
                if job.offer.is_some() {
                    Self::Expired
                } else {
                    Self::Idle
                }
            }
            _ => Self::Idle,
        };
    }
}

pub(super) struct Job {
    answer: Receiver<Response>,
    done: Receiver<Option<(Worker, Instant)>>,
    offer: Option<(Worker, Instant)>,
    pending: bool,
    pub(super) stop: Option<BudgetShared<AtomicBool>>,
    tally: Tally,
    room: Option<td_alloc::Charge>,
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

impl Job {
    fn poll(&mut self) {
        if self.pending {
            match self.done.try_recv() {
                Ok(offer) => self.offer = offer,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {}
            }
            self.pending = false;
            if self.offer.is_some() {
                // The prefix already owns a charge under PAGES.
                self.room = None;
            }
        }
    }

    pub(super) fn expired(&mut self, now: Instant) -> bool {
        self.poll();
        self.offer.as_ref().is_some_and(|(_, end)| now >= *end)
    }

    pub(super) fn transfer(&mut self) -> Option<Worker> {
        self.poll();
        self.offer.take().map(|(slot, _)| slot)
    }

    pub(super) fn tally(&self) -> Option<Tally> {
        self.tally.try_clone().ok()
    }

    pub(super) fn receive(self, gone: &dyn Fn() -> bool) -> Option<Response> {
        while !gone() {
            match self.answer.recv_timeout(Duration::from_millis(30)) {
                Ok(response) => return Some(response),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        None
    }
}

impl Parked {
    /// Whether its page is on the way behind the tab shown.
    pub(super) fn arriving(&self) -> bool {
        matches!(&self.behind, Behind::Running(job) if job.pending)
    }
}

impl App {
    fn background_job(&self, tab: &Parked) -> Option<Job> {
        let entry = tab.here.as_ref()?;
        if entry.source || entry.posted.is_some() {
            return None;
        }
        let first = entry.resume.as_ref()?.share();
        let budget = &self.window_budget;
        let url = copy_url(budget, &entry.url)?;
        let fragment_bytes = entry.fragment.as_ref().map_or(0, |s| s.len() + 1);
        let site = td_alloc::string_in(budget, &url.destination.host).ok()?;
        let cookies = self.cookies.try_clone().ok()?;
        let blocking = self.blocking.try_clone().ok()?;
        let fetcher = Arc::clone(&self.fetcher);
        let tally = Tally::new(budget).ok()?;
        let count = tally.try_clone().ok()?;
        let stop = BudgetShared::new(budget, AtomicBool::new(false)).ok()?;
        let cancel = stop.try_clone().ok()?;
        let root = self.renderer.budget();
        if root.limit().saturating_sub(root.used()) < HOLD.saturating_add(self.keep_reserve) {
            return None;
        }
        let room = root.charge(HOLD).ok()?;
        let memory = root.try_clone().ok()?;
        let (tx, answer) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        self.workers.fetch_add(1, Ordering::SeqCst);
        let worker = Worker(Arc::clone(&self.workers));
        subresource::fetch_thread(budget, "td-web background")
            .spawn(move || {
                let screen = Screen::navigation(&blocking, &count, &site);
                let mut navigation = fetch::Navigation::new(&memory);
                navigation.fragment_bytes = fragment_bytes;
                let response = fetch::navigate_with_cache(
                    &screen,
                    fetcher.as_ref(),
                    &cookies,
                    (url, first),
                    &|| cancel.load(Ordering::SeqCst),
                    None,
                    (None, &mut navigation),
                )
                .map(|loaded| (loaded, navigation.charge, navigation.tail));
                drop(cookies);
                let offer = response
                    .as_ref()
                    .ok()
                    .and_then(|(_, _, tail)| tail.as_ref())
                    .map(|tail| (worker, tail.expires));
                // Publish the reservation first. A ready stream never
                // needs to acquire a second navigation slot on selection.
                let _ = finished.send(offer);
                let _ = tx.send(response);
            })
            .ok()?;
        Some(Job {
            answer,
            done,
            pending: true,
            stop: Some(stop),
            tally,
            room: Some(room),
            offer: None,
        })
    }

    pub(super) fn clear_behind(&mut self) {
        fetch::cache::Cache::retire(&mut self.page_cache);
        for tab in self.tabs.parked_mut() {
            tab.behind.discard();
        }
        self.redraw = true;
    }

    pub(super) fn expire_behind(&mut self, now: Instant) {
        for tab in self.tabs.parked_mut() {
            if let Behind::Running(job) = &mut tab.behind {
                let pending = job.pending;
                if job.expired(now) {
                    tab.behind = Behind::Expired;
                    self.redraw = true;
                } else {
                    self.redraw |= pending != job.pending;
                }
            }
        }
    }

    pub(super) fn poll_behind(&mut self) {
        let occupied = self
            .tabs
            .iter()
            .flatten()
            .filter(|tab| matches!(tab.behind, Behind::Running(_)))
            .count();
        if occupied >= LIMIT || self.workers.load(Ordering::SeqCst) >= LIMIT {
            return;
        }
        let Some(tab) = self
            .tabs
            .iter()
            .flatten()
            .find(|t| matches!(t.behind, Behind::Queued))
        else {
            return;
        };
        let job = self.background_job(tab);
        if let Some(tab) = self
            .tabs
            .parked_mut()
            .find(|t| matches!(t.behind, Behind::Queued))
        {
            tab.behind = job.map_or(Behind::Idle, Behind::Running);
            self.redraw = true;
        }
    }

    pub(super) fn background_busy(&self) -> bool {
        self.tabs
            .iter()
            .flatten()
            .any(|tab| matches!(&tab.behind, Behind::Running(job) if job.pending))
    }
}
