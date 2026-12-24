//! Only an explicitly opened background GET is started early. It still
//! has exactly one consumer. A parked tab has no script or layout task.
use super::*;

const LIMIT: usize = 2;
const HOLD: usize = fetch::MAX_DOCUMENT as usize + (1 << 20);

type Response = Result<(fetch::Loaded, Option<td_alloc::Charge>), String>;

#[derive(Default)]
pub(super) enum Behind {
    #[default]
    Idle,
    Queued,
    Running(Job),
}

pub(super) struct Job {
    answer: Receiver<Response>,
    done: Receiver<()>,
    pending: bool,
    pub(super) stop: Option<BudgetShared<AtomicBool>>,
    tally: Tally,
    title: td_alloc::BudgetString,
    _room: td_alloc::Charge,
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

impl Job {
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
    pub(super) fn strip_label(&self) -> &str {
        match &self.behind {
            Behind::Running(job) if job.pending => job.title.as_str(),
            _ => self.label.as_str(),
        }
    }
}

impl App {
    fn background_job(&self, tab: &Parked) -> Option<Job> {
        let entry = tab.here.as_ref()?;
        if entry.source || entry.posted.is_some() {
            return None;
        }
        let first = entry.resume?;
        let budget = &self.window_budget;
        let url = copy_url(budget, &entry.url)?;
        let site = td_alloc::string_in(budget, &url.destination.host).ok()?;
        let cookies = self.cookies.try_clone().ok()?;
        let blocking = self.blocking.try_clone().ok()?;
        let fetcher = Arc::clone(&self.fetcher);
        let tally = Tally::new(budget).ok()?;
        let count = tally.try_clone().ok()?;
        let stop = BudgetShared::new(budget, AtomicBool::new(false)).ok()?;
        let cancel = stop.try_clone().ok()?;
        let mut label = [0; MAX_TAB_LABEL];
        let title = td_alloc::BudgetString::copy(
            budget,
            marked(&mut label, LOADING_MARK, tab.label.as_str()),
        )
        .ok()?;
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
                let _worker = worker;
                let screen = Screen::navigation(&blocking, &count, &site);
                let mut navigation = fetch::Navigation::new(&memory);
                let response = fetch::navigate_with_cache(
                    &screen,
                    fetcher.as_ref(),
                    &cookies,
                    (url, first),
                    &|| cancel.load(Ordering::SeqCst),
                    None,
                    (None, &mut navigation),
                )
                .map(|loaded| (loaded, navigation.charge));
                drop(cookies);
                let _ = tx.send(response);
                drop(finished);
            })
            .ok()?;
        Some(Job {
            answer,
            done,
            pending: true,
            stop: Some(stop),
            tally,
            title,
            _room: room,
        })
    }

    pub(super) fn clear_behind(&mut self) {
        fetch::cache::Cache::retire(&mut self.page_cache);
        for tab in self.tabs.parked_mut() {
            tab.behind = Behind::Idle;
        }
        self.redraw = true;
    }

    pub(super) fn poll_behind(&mut self) {
        let mut occupied = 0;
        for tab in self.tabs.parked_mut() {
            if let Behind::Running(job) = &mut tab.behind {
                if job.pending && matches!(job.done.try_recv(), Err(TryRecvError::Disconnected)) {
                    job.pending = false;
                    self.redraw = true;
                }
                occupied += 1;
            }
        }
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
