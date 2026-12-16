//! The render worker owns every task on an admitted document. The window
//! can post a hit and stop a task without ever taking the session lock.
use super::{
    measure_for, Budget, BudgetShared, BudgetString, Cancel, Lane, Page, Renderer, SharedFonts,
    Want,
};
use std::hash::{BuildHasher, RandomState};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, PoisonError,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use td_html::{document::NodeId, html5::MAX_TREE_BYTES};
use td_js::{EngineOptions, Host, StrView};
use td_js_web::Session;
use td_page::{
    pipeline,
    tree::{Source, Tree},
};

const SCRIPT: usize = 32 << 20;
const DEADLINE_MS: u64 = 2_000;

struct Clock<'a> {
    start: Instant,
    stopped: &'a AtomicBool,
}
impl Host for Clock<'_> {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn random_u64(&mut self) -> u64 {
        RandomState::new().hash_one("random")
    }
    fn wall_time_ms(&mut self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(t) => i64::try_from(t.as_millis()).unwrap_or(i64::MAX),
            Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
        }
    }
    fn now(&mut self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
    fn deadline(&self) -> Option<u64> {
        Some(DEADLINE_MS)
    }
    fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

type Live = BudgetShared<Mutex<Session>>;

fn snapshot(session: &mut Session, page: &Budget) -> Option<BudgetShared<Tree>> {
    let budget = page
        .child(MAX_TREE_BYTES.saturating_add(Budget::metadata_bytes()))
        .ok()?;
    let tree = Tree::from_snapshot(session.snapshot(&budget).ok()?, page).ok()?;
    BudgetShared::new(page, tree).ok()
}

pub struct Script {
    // A stopped document keeps its restrictions, even after giving up
    // the engine. Its snapshots can no longer be used to post a task.
    live: Option<Live>,
}

pub(super) fn load(
    markup: &str,
    page: &Budget,
    stopped: &AtomicBool,
) -> Option<(Script, BudgetShared<Tree>)> {
    let budget = page.child(SCRIPT).ok()?;
    let options = EngineOptions {
        hash_key: std::array::from_fn(|i| RandomState::new().hash_one(i)),
        stress: false,
        verify: false,
        print: false,
    };
    let mut host = Clock {
        start: Instant::now(),
        stopped,
    };
    let mut session = Session::load(markup, &budget, options, &mut host).ok()??;
    let tree = snapshot(&mut session, page)?;
    let live = BudgetShared::new(&budget, Mutex::new(session)).ok()?;
    Some((Script { live: Some(live) }, tree))
}

/// A completed click's fresh layout, if it changed the tree, and
/// whether the event cancelled its default action.
pub type Outcome = Result<(Option<Page>, bool), ()>;
type Answer = BudgetShared<Mutex<Option<Outcome>>>;

pub struct Pending {
    answer: Answer,
    cancel: Cancel,
}

impl Pending {
    pub fn take(&self) -> Option<Outcome> {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub fn cancel(self, renderer: &Renderer) {
        let made = {
            let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
            self.cancel.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(Ok((Some(page), _))) = made {
            renderer.let_go(super::Dropped::Page(page));
        }
    }
}

pub struct Task {
    live: Live,
    target: NodeId,
    want: Want,
    markup: BudgetShared<BudgetString>,
    page: Budget,
    fonts: SharedFonts,
    pending: Pending,
    rung: pipeline::Rung,
    done: bool,
}

impl Script {
    pub fn running(&self) -> bool {
        self.live.is_some()
    }

    pub fn stop(&mut self, renderer: &Renderer) {
        if let Some(live) = self.live.take() {
            renderer.let_go(super::Dropped::Session(live))
        }
    }

    pub fn dispatch(
        &self,
        renderer: &Renderer,
        page: &Page,
        want: Want,
        target: NodeId,
    ) -> Option<Pending> {
        let cancel = BudgetShared::new(&page.budget, AtomicBool::new(false)).ok()?;
        let answer = BudgetShared::new(&page.budget, Mutex::new(None)).ok()?;
        let task = Task {
            live: self.live.as_ref()?.try_clone().ok()?,
            target,
            want,
            markup: page.markup.as_ref()?.try_clone().ok()?,
            page: page.budget.try_clone().ok()?,
            fonts: renderer.0.fonts.try_clone().ok()?,
            rung: page.rung,
            done: false,
            pending: Pending {
                answer: answer.try_clone().ok()?,
                cancel: cancel.try_clone().ok()?,
            },
        };
        renderer.post(Lane::Click(task)).ok()?;
        Some(Pending { answer, cancel })
    }
}

impl Task {
    fn execute(&self) -> Option<(Option<Page>, bool)> {
        let mut session = self.live.lock().ok()?;
        let stopped = &self.pending.cancel;
        let mut host = Clock {
            start: Instant::now(),
            stopped,
        };
        if host.cancelled() {
            return None;
        }
        let prevented = session.click(&mut host, self.target).ok()?;
        if !session.dirty() {
            return Some((None, prevented));
        }
        let tree = snapshot(&mut session, &self.page)?;
        drop(session);
        let mut measure = measure_for(self.fonts.as_ref().as_ref(), self.want, &self.page);
        let mut page = pipeline::styled_page(
            tree,
            Some(self.markup.try_clone().ok()?),
            None,
            self.want,
            &mut measure,
            stopped,
            &self.page,
        )
        .ok()?;
        // F9 temporarily suppresses the author's styles. It must still
        // be possible to ask for them again after a mutation.
        if !self.want.styles
            && page.rung == pipeline::Rung::UserAgent
            && page.notes.styles.is_none()
        {
            page.rung = self.rung;
        }
        (page.tree.source() == Source::Markup).then_some((Some(page), prevented))
    }

    pub(super) fn run(mut self) {
        let made = self.execute().ok_or(());
        let mut slot = self
            .pending
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.pending.cancel.load(Ordering::SeqCst) {
            *slot = Some(made)
        }
        self.done = true;
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // The lane may be lost or the worker may unwind before it answers.
        let mut slot = self
            .pending
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(Err(()))
        }
    }
}
