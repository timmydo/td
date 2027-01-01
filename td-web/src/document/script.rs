//! The render worker owns every task on an admitted document. The window
//! can post a hit and stop a task without ever taking the session lock.
use super::{
    measure_for, Budget, BudgetShared, BudgetString, Cancel, Lane, Page, Renderer, SharedFonts,
    Want,
};
use crate::cookies::script as cookie;
use crate::subresource::assets::{Access, Limit};
use crate::subresource::download::Downloads;
use crate::subresource::late;
use crate::subresource::request::{Exchange, Request};
use crate::subresource::socket::Sockets;
use std::hash::{BuildHasher, RandomState};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Mutex, PoisonError,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use td_charset::Encoding;
use td_html::{
    document::{Document, NodeId},
    html5::MAX_TREE_BYTES,
};
use td_js::{Binding, BindingError, EngineOptions, Host, Reply, StrView};
use td_js_web::{
    script::{Resource, Resources},
    Session, StoredSession,
};
use td_page::{
    gather::Sheets,
    pipeline,
    tree::{Source, Tree},
};

mod layout;
pub(super) use layout::Layout;
pub mod history;
use history::{History, Position};
pub mod storage;
pub use storage::Grant;

const SCRIPT: usize = 32 << 20;

fn elapsed(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// One navigation and the tasks of the resulting document. The window
/// never needs the storage or session lock to read this timestamp.
pub struct Activity {
    epoch: Instant,
    started: AtomicU64,
}

impl Activity {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            started: AtomicU64::new(u64::MAX),
        }
    }

    fn phase(&self, phase: td_js_web::TaskPhase) {
        use td_js_web::TaskPhase;
        let stamp = match phase {
            TaskPhase::Started => elapsed(self.epoch),
            TaskPhase::Suspended => return,
            TaskPhase::Finished => u64::MAX,
        };
        self.started.store(stamp, Ordering::Release);
    }

    pub fn slow(&self, now: u64) -> bool {
        now.saturating_sub(self.started.load(Ordering::Acquire)) >= td_js_web::SLOW_TASK_MS
    }
}

struct Clock<'a> {
    window: td_js_web::WindowState,
    epoch: Instant,
    activity: &'a Activity,
    stopped: &'a AtomicBool,
    cookie: Option<cookie::Access<'a>>,
    disk: Option<storage::Disk<'a>>,
    layout: Option<Layout<'a>>,
    history: bool,
    fragment: Option<&'a str>,
    tally: Option<&'a crate::blocking::Tally>,
}
impl<'a> Clock<'a> {
    fn new(epoch: Instant, stopped: &'a AtomicBool, activity: &'a Activity) -> Self {
        Self {
            epoch,
            window: td_js_web::WindowState::default(),
            activity,
            stopped,
            cookie: None,
            disk: None,
            layout: None,
            history: false,
            fragment: None,
            tally: None,
        }
    }
}
impl Host for Clock<'_> {
    fn allow_compile_strings(&self) -> bool {
        // The bindings intersect this grant with every document policy.
        true
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        let denied = || BindingError::Type("Binding unavailable");
        if !call.text(0)?.same(StrView::Latin1(b"cookie")) {
            return Err(denied());
        }
        let stopped = self.stopped;
        self.cookie.as_mut().ok_or_else(denied)?.binding(call, || {
            if stopped.load(Ordering::SeqCst) {
                return Err(td_js::Termination::Cancelled);
            }
            Ok(())
        })
    }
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
        elapsed(self.epoch)
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

pub type Live = BudgetShared<Mutex<Running>>;

pub struct Running {
    route: Option<crate::realms::Route>,
    published: Option<td_js_web::LayoutVersion>,
    // The window must not free a module graph when it drops a request.
    transfer: Option<BudgetShared<Exchange>>,
    worker_turn: bool,
    styles: late::Collector,
    encoding: Encoding,
    grant: Grant,
    session: StoredSession,
    cookies: cookie::Document,
}

fn next_task(session: &StoredSession) -> Option<u64> {
    if session.worker_pending() {
        Some(0)
    } else {
        session.next_timer_ms()
    }
}

fn surface(session: &StoredSession, id: NodeId) -> Option<td_page::canvas::Canvas<'_>> {
    let bitmap = session.canvas(id)?;
    Some(td_page::canvas::Canvas {
        width: bitmap.width,
        height: bitmap.height,
        revision: bitmap.revision,
        rgba: bitmap.rgba,
    })
}

fn snapshot(
    session: &mut StoredSession,
    page: &Budget,
    previous: Option<&Tree>,
) -> Option<BudgetShared<Tree>> {
    let base = session.base().ok()?;
    let document = match previous.map(Tree::document) {
        Some(old) => session.snapshot_over(old.budget(), Some(old)),
        None => {
            let budget = page
                .child(MAX_TREE_BYTES.saturating_add(Budget::metadata_bytes()))
                .ok()?;
            session.snapshot_over(&budget, None)
        }
    }
    .ok()?;
    project(
        document,
        page,
        previous,
        base,
        |id| Some((public(session.control(id)?), session.edited_text(id))),
        |id| surface(session, id),
    )
}

fn public(control: td_js_web::Control<'_>) -> td_page::controls::Public<'_> {
    use td_page::controls::Public;
    match control {
        td_js_web::Control::Text(t) => Public::Text(t),
        td_js_web::Control::Checkbox(b) => Public::Checkbox(b),
    }
}

fn project<'a>(
    document: Document,
    page: &Budget,
    previous: Option<&Tree>,
    base: Option<BudgetShared<td_url::Url>>,
    control: impl FnMut(NodeId) -> Option<(td_page::controls::Public<'a>, bool)>,
    surface: impl FnMut(NodeId) -> Option<td_page::canvas::Canvas<'a>>,
) -> Option<BudgetShared<Tree>> {
    let mut tree = Tree::from_snapshot_with_edits(document, page, base, control).ok()?;
    if let Some(previous) = previous {
        tree.restore_interaction(previous, page).ok()?;
    }
    let tree = tree
        .with_canvases(page, previous, crate::pictures::FIT_WORK, surface)
        .ok()?;
    BudgetShared::new(page, tree).ok()
}

#[derive(Clone, Copy, Default)]
pub struct Watch {
    pub ui: td_js_web::UiInterest,
    pub active: bool,
    pub last: bool,
    pub images: bool,
    sampled: Option<(Want, (f64, f64), u64)>,
    earliest: u64,
}

pub struct Script {
    pub initial_window: td_js_web::WindowRequests,
    pub local_forms: bool,
    /// What the page's policies say of its base, forms and links.
    pub rules: Option<BudgetShared<Resources>>,
    pub site: Option<crate::sites::Document>,
    #[cfg(test)]
    pub refit_work: Option<u64>,
    pub activity: BudgetShared<Activity>,
    // A stopped document keeps its restrictions, even after giving up
    // the engine. Its snapshots can no longer be used to post a task.
    live: Option<Live>,
    epoch: Instant,
    next: Option<u64>,
    pub watch: Watch,
    pub request: Option<Request>,
    pub sheet: Option<late::Pending>,
    pub sockets: Sockets,
    pub downloads: Downloads,
    pub next_turn: usize,
    pub history: Option<History>,
    pub initial_navigation: Option<td_js_web::Navigation>,
    pub images: Option<Access>,
    pub fonts: Option<Access>,
    /// What its sheets may be asked under; none off `https`.
    pub resources: Option<BudgetShared<Resources>>,
}

fn inline_hash(source: &[u8], out: &mut td_js_web::script::InlineHash) -> bool {
    use td_js_web::script::InlineHash;
    use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};
    match out {
        InlineHash::Sha256(buf) => {
            td_encoding::base64_into(&Sha256::digest(source), buf) == Some(buf.len())
        }
        InlineHash::Sha384(buf) => {
            td_encoding::base64_into(&Sha384::digest(source), buf) == Some(buf.len())
        }
        InlineHash::Sha512(buf) => {
            td_encoding::base64_into(&Sha512::digest(source), buf) == Some(buf.len())
        }
    }
}

fn note_memory(error: &td_js::Termination, tally: Option<&crate::blocking::Tally>) {
    if let (td_js::Termination::OutOfMemory, Some(tally)) = (error, tally) {
        tally.scripts().memory();
    }
}

pub(super) fn prepare(
    markup: &str,
    page: &Budget,
    stopped: &AtomicBool,
    url: &td_url::Url,
    grant: &Grant,
) -> Option<(td_js_web::Prepared, Grant)> {
    let session = grant.for_session()?;
    let budget = page.child(SCRIPT).ok()?;
    let mut host = Clock::new(Instant::now(), stopped, &grant.activity);
    host.tally = session.told();
    let document = crate::blocking::page_text(url, &budget).ok()?;
    let prepare = if grant.other_scripts && url.https {
        Session::prepare_cross_site
    } else {
        Session::prepare_with_policy
    };
    let mut prepared = prepare(
        markup,
        &budget,
        &mut host,
        url.https,
        &document,
        grant.policy.as_ref(),
        inline_hash,
    )
    .inspect_err(|e| note_memory(e, session.told()))
    .ok()??;
    if url.https && !prepared.has_external() {
        prepared.enable_dynamic_import(None);
    }
    drop(host);
    Some((prepared, session))
}

pub(super) fn start(
    mut prepared: td_js_web::Prepared,
    layout: Layout<'_>,
    stopped: &AtomicBool,
    mut grant: Grant,
    url: &td_url::Url,
    encoding: Encoding,
) -> Option<(Script, BudgetShared<Tree>)> {
    let local_forms = prepared.local_forms();
    let shared = |rules: Option<&BudgetShared<Resources>>| rules.map(|r| r.try_clone()).transpose();
    let rules = shared(prepared.rules()).ok()?;
    let (route, site, _scope) = if let Some(pool) = grant.sites.take() {
        let navigation = grant.navigation.take()?;
        if navigation.load(Ordering::SeqCst) {
            return None;
        }
        let route = crate::realms::Route::open(&pool, url)?;
        if navigation.load(Ordering::SeqCst) {
            return None;
        }
        let scope = route.enter(crate::realms::Stop::Start(navigation))?;
        let site = route.observer()?;
        prepared.isolate(route.link());
        (Some(route), Some(site), Some(scope))
    } else if cfg!(test) {
        (None, None, None)
    } else {
        return None;
    };
    let budget = prepared.budget().try_clone().ok()?;
    let options = EngineOptions {
        hash_key: std::array::from_fn(|i| RandomState::new().hash_one(i)),
        stress: false,
        verify: false,
        print: false,
    };
    let epoch = Instant::now();
    let mut cookies = cookie::Document::new(url, &budget).ok()?;
    let mut host = Clock::new(epoch, stopped, &grant.activity);
    let page = layout.page;
    let resources = shared(prepared.resources()).ok()?;
    let limit = |kind, inline| {
        let resources = resources.as_ref()?;
        Limit::new(url, page, (resources, kind), inline)
    };
    let images = limit(Resource::Image, false);
    let fonts = limit(Resource::Font, prepared.inline_style_imports());
    host.layout = Some(layout);
    host.tally = grant.told();
    host.history = grant.history;
    host.fragment = grant.fragment.as_deref();
    host.cookie = Some(cookies.access(&grant.cookies));
    host.disk = grant.disk();
    if url.https {
        prepared
            .enable_worker_requests()
            .inspect_err(|e| note_memory(e, grant.told()))
            .ok()?;
        prepared
            .enable_sockets()
            .inspect_err(|e| note_memory(e, grant.told()))
            .ok()?;
    }
    prepared.enable_document_cookie();
    let origin = url.origin();
    let mut session = grant.with(|storage, tab| {
        if url.https {
            storage.start_with_fetch(origin, tab, prepared, options, &mut host, &budget)
        } else {
            storage.start(origin, tab, prepared, options, &mut host)
        }
        .inspect_err(|e| note_memory(e, grant.told()))
        .ok()?
    })?;
    drop(host);
    grant.fragment = None;
    let tree = snapshot(&mut session, page, None)?;
    let history = match session.history() {
        Some(state) => Some(History::new(Position::capture(state, origin, page)?, page)?),
        None => None,
    };
    let initial_navigation = session.take_navigation();
    let request = Request::take(&mut session, false, encoding)?;
    let mut sockets = Sockets::default();
    sockets.refresh(&mut session)?;
    let activity = grant.activity.try_clone().ok()?;
    let next = next_task(&session);
    let watch = Watch {
        images: session.observes_images(),
        active: session.observations().is_some(),
        ui: session.ui_interest(),
        ..Watch::default()
    };
    let initial_window = session.take_window_requests();
    let live = BudgetShared::new(
        &budget,
        Mutex::new(Running {
            route,
            published: session.layout_version(),
            worker_turn: true,
            styles: late::Collector::new(
                (url.https && resources.is_some()).then(|| td_page::gather::Scripted {
                    inline_imports: false,
                    upgrades: rules.as_ref().is_some_and(|r| r.upgrades()),
                }),
                history.is_none().then_some(url),
                &tree,
                page,
            )?,
            transfer: request.as_ref().map(Request::retain).transpose().ok()?,
            encoding,
            grant,
            session,
            cookies,
        }),
    )
    .ok()?;
    Some((
        Script {
            initial_window,
            local_forms,
            rules,
            site,
            #[cfg(test)]
            refit_work: Some(crate::pictures::FIT_WORK),
            activity,
            sockets,
            next_turn: 0,
            downloads: Downloads::default(),
            history,
            initial_navigation,
            images,
            fonts,
            resources,
            live: Some(live),
            epoch,
            next,
            watch,
            request,
            sheet: None,
        },
        tree,
    ))
}

#[derive(Clone, Copy)]
pub enum KeyName {
    Named(&'static str),
    Character(char),
}

#[derive(Clone, Copy)]
pub struct Key {
    pub name: KeyName,
    pub code: &'static str,
    pub ctrl: bool,
    pub alt: bool,
    pub up: bool,
    pub shift: bool,
    pub repeat: bool,
}

impl Key {
    pub fn press(name: KeyName, shift: bool, repeat: bool) -> Self {
        Self {
            name,
            shift,
            repeat,
            code: "",
            up: false,
            ctrl: false,
            alt: false,
        }
    }
    fn event(self, text: &mut [u8; 4]) -> td_js_web::KeyEvent<'_> {
        let key = match self.name {
            KeyName::Named(s) => s,
            KeyName::Character(c) => c.encode_utf8(text),
        };
        td_js_web::KeyEvent {
            kind: if self.up {
                td_js_web::KeyKind::Up
            } else {
                td_js_web::KeyKind::Down
            },
            key,
            code: self.code,
            shift: self.shift,
            repeat: self.repeat,
            ctrl: self.ctrl,
            alt: self.alt,
            meta: false,
        }
    }
}

pub enum Event {
    Passkey(Option<BudgetShared<crate::app::passkey::Answer>>),
    Click(NodeId, Option<NodeId>, td_js_web::UiEvent),
    Ui(NodeId, td_js_web::UiKind, td_js_web::UiEvent),
    Disclose(NodeId),
    Key(NodeId, Key),
    Text(NodeId, BudgetString, Option<char>),
    Check(NodeId, bool),
    Change(NodeId),
    Reset(NodeId, BudgetShared<Tree>),
    Timer,
    Observe,
    Image(NodeId, bool),
    Sheet(late::Pending),
    Traverse(i32),
    Fragment(BudgetString),
    Request(Request),
    Socket(usize),
    Download(usize),
}

/// A task updates the window's copy of the next deadline even if
/// nothing in the document changed.
pub struct Update {
    pub window: td_js_web::WindowRequests,
    pub controls_only: bool,
    pub submission: Option<td_js_web::FormRequest>,
    pub passkey: Option<td_js_web::PasskeyRequest>,
    pub direct: Option<(NodeId, BudgetShared<crate::app::passkey::Answer>)>,
    pub watch: Watch,
    pub history: Option<Position>,
    pub navigation: Option<td_js_web::Navigation>,
    pub sockets: Sockets,
    pub downloads: Downloads,
    pub page: Option<Page>,
    pub images_changed: bool,
    pub sheets_changed: bool,
    pub sheet: late::Change,
    pub prevented: bool,
    pub next: Option<u64>,
    pub request: Option<Request>,
}
pub type Outcome = Result<Update, ()>;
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
        if let Some(Ok(Update {
            page: Some(page), ..
        })) = made
        {
            renderer.let_go(super::Dropped::Page(page));
        }
    }
}

pub struct Task {
    window: td_js_web::WindowState,
    offsets: Option<td_alloc::BudgetVec<td_page::page::BoxPosition>>,
    inner_revision: u64,
    retained: usize,
    watch: Watch,
    refit: Option<(BudgetShared<td_page::page::Laid>, u64)>,
    live: Live,
    sockets: Sockets,
    downloads: Downloads,
    history: Option<BudgetShared<history::Cursor>>,
    pictures: Option<td_page::inline::Set>,
    track_icons: bool,
    page_fonts: Option<BudgetShared<td_page::faces::PageFonts>>,
    previous: BudgetShared<Tree>,
    sheets: Option<BudgetShared<Sheets>>,
    event: Event,
    take_request: bool,
    epoch: Instant,
    want: Want,
    scroll: (f64, f64),
    markup: BudgetShared<BudgetString>,
    page: Budget,
    fonts: SharedFonts,
    pending: Pending,
    rung: pipeline::Rung,
    omitted: usize,
    done: bool,
}

impl Drop for Script {
    fn drop(&mut self) {
        self.sockets.cancel();
        self.downloads.cancel();
    }
}

impl Script {
    fn refit_source(
        &self,
        page: &Page,
        want: Want,
        fonts: Option<&BudgetShared<td_page::faces::PageFonts>>,
    ) -> Option<(BudgetShared<td_page::page::Laid>, u64)> {
        #[cfg(test)]
        let work = self.refit_work?;
        #[cfg(not(test))]
        let work = crate::pictures::FIT_WORK;
        let old = page.laid.as_ref()?;
        if page.rung != pipeline::Rung::Own
            || !(old.can_refit_canvases() || old.can_refresh_controls() || old.can_refresh_text())
            || old.want != want
            || !std::ptr::eq(old.tree(), page.tree.as_ref())
            || !old.budget().ptr_eq(&page.budget)
        {
            return None;
        }
        match (old.fonts(), fonts) {
            (None, None) => (),
            (Some(a), Some(b)) if BudgetShared::ptr_eq(a, b) => (),
            _ => return None,
        }
        Some((old.try_clone().ok()?, work))
    }

    pub fn timer_wait(&self) -> Option<u64> {
        self.next
            .map(|deadline| deadline.saturating_sub(elapsed(self.epoch)))
    }

    pub fn observation_wait(
        &self,
        want: Want,
        scroll: (f64, f64),
        inner_revision: u64,
    ) -> Option<u64> {
        let watch = self.watch;
        (watch.active && watch.sampled != Some((want, scroll, inner_revision)))
            .then(|| watch.earliest.saturating_sub(elapsed(self.epoch)))
    }

    pub fn layout_changed(&mut self) {
        self.watch.sampled = None;
    }

    pub fn schedule(&mut self, next: Option<u64>) {
        self.next = next;
    }

    pub fn running(&self) -> bool {
        self.live.is_some()
    }

    /// The page is shown as its scripts made it.
    pub fn begun(&self) {
        if let Some(running) = self.live.as_ref().and_then(|live| live.try_lock().ok()) {
            if let Some(tally) = running.grant.told() {
                tally.scripts().begin();
            }
        }
    }

    pub fn stop(&mut self, renderer: &Renderer) {
        for limit in [&self.images, &self.fonts].into_iter().flatten() {
            limit.stop();
        }
        self.next = None;
        self.watch = Watch::default();
        self.request = None;
        self.sheet = None;
        self.sockets.cancel();
        self.downloads.cancel();
        self.sockets = Sockets::default();
        self.downloads = Downloads::default();
        self.site = None;
        if let Some(live) = self.live.take() {
            renderer.let_go(super::Dropped::Session(live))
        }
    }

    pub fn dispatch(
        &self,
        renderer: &Renderer,
        page: &Page,
        (images, fonts): (
            Option<&crate::pictures::Pictures>,
            Option<&crate::fonts::Fonts>,
        ),
        want: Want,
        (scroll, window, shown): (
            (f64, f64),
            td_js_web::WindowState,
            Option<&td_page::page::Laid>,
        ),
        event: Event,
    ) -> Option<Pending> {
        let cancel = BudgetShared::new(&page.budget, AtomicBool::new(false)).ok()?;
        let answer = BudgetShared::new(&page.budget, Mutex::new(None)).ok()?;
        let images = images.filter(|p| p.for_layout());
        let task = Task {
            window,
            inner_revision: shown.map_or(0, td_page::page::Laid::scroll_revision),
            offsets: shown
                .map(|view| view.box_positions(&page.budget))
                .transpose()
                .ok()?,
            track_icons: self.images.is_some(),
            retained: page.laid.as_ref().map_or_else(
                || page.tree.document().charged_bytes(),
                |old| old.snapshot_bytes(),
            ),
            watch: self.watch,
            refit: if images.is_none() {
                self.refit_source(page, want, fonts.and_then(crate::fonts::Fonts::fonts))
            } else {
                None
            },
            sockets: self.sockets.try_clone()?,
            downloads: self.downloads.try_clone()?,
            history: self
                .history
                .as_ref()
                .map(|h| h.position.current.try_clone())
                .transpose()
                .ok()?,
            live: self.live.as_ref()?.try_clone().ok()?,
            page_fonts: fonts
                .and_then(crate::fonts::Fonts::fonts)
                .map(BudgetShared::try_clone)
                .transpose()
                .ok()?,
            pictures: images
                .map(|p| p.set(&page.tree, &want.environment(), &page.budget))
                .transpose()
                .ok()?,
            previous: page.tree.try_clone().ok()?,
            sheets: page
                .sheets
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()
                .ok()?,
            event,
            take_request: self.request.is_none(),
            epoch: self.epoch,
            want,
            scroll,
            markup: page.markup.as_ref()?.try_clone().ok()?,
            page: page.budget.try_clone().ok()?,
            fonts: renderer.0.fonts.try_clone().ok()?,
            rung: page.rung,
            omitted: page.notes.omitted,
            done: false,
            pending: Pending {
                answer: answer.try_clone().ok()?,
                cancel: cancel.try_clone().ok()?,
            },
        };
        renderer.post(Lane::Script(task)).ok()?;
        Some(Pending { answer, cancel })
    }
}

impl Task {
    fn execute(&mut self) -> Option<Update> {
        let mut sockets = std::mem::take(&mut self.sockets);
        let mut downloads = std::mem::take(&mut self.downloads);
        let mut live = self.live.lock().ok()?;
        let Running {
            route,
            published,
            transfer,
            worker_turn,
            styles,
            encoding,
            grant,
            session,
            cookies,
        } = &mut *live;
        let (mut sheet, settled) = match &self.event {
            Event::Sheet(answer) => styles.receive(answer, &mut self.sheets, &self.page),
            _ => (late::Change::Keep, None),
        };
        if settled.is_some() {
            self.refit = None;
            self.page_fonts = None;
        }
        let clean = published.filter(|v| {
            settled.is_none() && !session.dirty() && session.layout_version() == Some(*v)
        });
        let stopped = &self.pending.cancel;
        let _scope = match route {
            Some(route) => Some(route.enter(crate::realms::Stop::Task(stopped.try_clone().ok()?))?),
            None if cfg!(test) => None,
            None => return None,
        };
        let mut host = Clock::new(self.epoch, stopped, &grant.activity);
        host.window = self.window;
        let mut layout = Layout::for_task(self);
        if matches!(self.event, Event::Observe) {
            layout.use_published(clean);
        }
        host.tally = grant.told();
        host.layout = Some(layout);
        if host.cancelled() {
            return None;
        }
        host.cookie = Some(cookies.access(&grant.cookies));
        host.disk = grant.disk();
        // Discard anything offered outside this click, including setup.
        let _ = session.take_submission();
        let mut direct = None;
        let Some(prevented) = grant.with(|storage, _| match &self.event {
            Event::Passkey(answer) => {
                let form = session
                    .finish_passkey(storage, &mut host, answer.as_ref().and_then(|a| a.fields()))
                    .ok()?;
                if let (Some(form), Some(answer)) = (form, answer) {
                    direct = Some((form, answer.try_clone().ok()?));
                }
                Some(false)
            }
            Event::Ui(target, kind, data) => session
                .ui_event(storage, &mut host, *target, *kind, *data)
                .ok(),
            Event::Click(target, activation, data) => session
                .click_at(storage, &mut host, *target, *activation, *data)
                .ok(),
            Event::Disclose(owner) => {
                session.disclose(storage, &mut host, *owner).ok()?;
                Some(false)
            }
            Event::Key(target, key) => session
                .keyboard(storage, &mut host, *target, key.event(&mut [0; 4]))
                .ok(),
            Event::Text(target, value, inserted) => {
                let mut buf = [0; 4];
                let data = inserted.map(|c| &*c.encode_utf8(&mut buf));
                session
                    .input(
                        storage,
                        &mut host,
                        *target,
                        td_js_web::Control::Text(value.as_str()),
                        data,
                    )
                    .ok()
            }
            Event::Check(target, checked) => {
                session
                    .input(
                        storage,
                        &mut host,
                        *target,
                        td_js_web::Control::Checkbox(*checked),
                        None,
                    )
                    .ok()?;
                session.change(storage, &mut host, *target).ok()
            }
            Event::Change(target) => session.change(storage, &mut host, *target).ok(),
            Event::Reset(form, tree) => {
                session
                    .reset_controls(storage, &mut host, |id| {
                        tree.public(id).is_some()
                            && td_page::controls::form_owner(tree, id) == Some(*form)
                    })
                    .ok()?;
                Some(false)
            }
            Event::Sheet(_) => {
                if let Some((node, loaded)) = settled {
                    session.sheet_event(storage, &mut host, node, loaded).ok()?;
                }
                Some(false)
            }
            Event::Image(node, loaded) => {
                session
                    .image_event(storage, &mut host, *node, *loaded)
                    .ok()?;
                Some(false)
            }
            Event::Request(request) => request.deliver(session, storage, &mut host),
            Event::Download(i) => downloads.deliver(*i, session, storage, &mut host),
            Event::Socket(index) => sockets.deliver(*index, session, storage, &mut host),
            Event::Traverse(delta) => session
                .traverse(storage, &mut host, *delta)
                .ok()
                .map(|_| false),
            Event::Fragment(fragment) => session
                .fragment(storage, &mut host, fragment)
                .ok()
                .map(|_| false),
            Event::Timer => {
                let timer_due = session
                    .next_timer_ms()
                    .is_some_and(|t| t <= elapsed(self.epoch));
                if session.worker_pending() && (*worker_turn || !timer_due) {
                    *worker_turn = false;
                    session.run_worker_slice(storage, &mut host).ok()?;
                } else {
                    *worker_turn = true;
                    session.run_due_timer(storage, &mut host).ok()?;
                }
                Some(false)
            }
            Event::Observe => {
                session.run_observers(storage, &mut host).ok()?;
                Some(false)
            }
        }) else {
            if let Some(reason) = session.termination() {
                note_memory(&reason, grant.told());
            }
            return None;
        };
        let window = session.take_window_requests();
        let layout = host.layout.take();
        let passkey = session
            .take_passkey()
            .filter(|_| matches!(self.event, Event::Click(..)));
        let submission = session
            .take_submission()
            .filter(|_| matches!(self.event, Event::Click(..)));
        drop(host);
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        // Release a stale private layout before budgeting other replies.
        let dirty = session.dirty() || settled.is_some();
        let controls_only = session
            .layout_version()
            .zip(clean)
            .is_some_and(|(now, old)| now.only_controls_changed(old));
        let icons_changed = |tree: &Tree| {
            self.track_icons && !crate::pictures::icon::same_sources(&self.previous, tree)
        };
        let measured = layout
            .filter(|_| dirty && settled.is_none())
            .and_then(|layout| {
                let version = session.layout_version()?;
                let page = layout.measured_page(version, &self.markup, stopped)?;
                // Geometry checks layout sources only. Rebuild a changed
                // icon collection through the ordinary publication path.
                (!icons_changed(&page.tree)).then_some((version, page))
            });
        sockets.refresh(session)?;
        downloads.refresh();
        let navigation = session.take_navigation();
        let history = Position::changed(self.history.as_deref(), session.history(), &self.page)?;
        let request = if self.take_request {
            let import_first = matches!(&self.event, Event::Request(r) if r.was_fetch());
            let Some(request) = Request::take(session, import_first, *encoding) else {
                if let Some(reason) = session.termination() {
                    note_memory(&reason, grant.told());
                }
                return None;
            };
            *transfer = request.as_ref().map(Request::retain).transpose().ok()?;
            request
        } else {
            None
        };
        let next = next_task(session);
        let watch = {
            let pending = session.observations();
            let mut watch = self.watch;
            watch.active = pending.is_some();
            watch.ui = session.ui_interest();
            watch.last = matches!(self.event, Event::Observe);
            watch.images = session.observes_images();
            if watch.last {
                watch.sampled = Some((self.want, self.scroll, self.inner_revision));
                watch.earliest = elapsed(self.epoch).saturating_add(16);
            }
            if pending != Some(false) || dirty {
                watch.sampled = None;
            }
            watch
        };
        if !dirty {
            return Some(Update {
                window,
                controls_only,
                submission,
                passkey,
                direct,
                watch,
                history,
                navigation,
                sockets,
                downloads,
                page: None,
                images_changed: false,
                sheets_changed: false,
                sheet,
                prevented,
                next,
                request,
            });
        }
        let candidate = measured.or_else(|| {
            let (old, work) = self.refit.as_ref()?;
            let version = session.layout_version()?;
            let clean = clean?;
            let controls = version.only_controls_changed(clean) && old.can_refresh_controls();
            if !(controls || version.only_canvas_changed(clean) && old.can_refit_canvases()) {
                return None;
            }
            let markup = Some(self.markup.try_clone().ok()?);
            let sheets = self
                .sheets
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()
                .ok()?;
            let page = if controls {
                pipeline::control_page_with_edits(old, markup, sheets, stopped, |id| {
                    Some((public(session.control(id)?), session.edited_text(id)))
                })
            } else {
                pipeline::canvas_page(old, markup, sheets, stopped, *work, |id| {
                    surface(session, id)
                })
            }
            .ok()?;
            Some((version, page))
        });
        if let Some((_, page)) =
            candidate.filter(|(version, _)| session.acknowledge_layout(*version))
        {
            *published = session.layout_version();
            return Some(Update {
                window,
                controls_only,
                submission,
                passkey,
                direct,
                watch,
                history,
                navigation,
                sockets,
                downloads,
                page: Some(page),
                images_changed: false,
                sheets_changed: false,
                sheet,
                prevented,
                next,
                request,
            });
        }
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        let tree = snapshot(session, &self.page, Some(&self.previous))?;
        *published = session.layout_version();
        let preserved = Sheets::preserves_sources(&self.previous, &tree);
        let sheets_changed =
            settled.is_some() || !preserved || self.previous.sheets().len() != tree.sheets().len();
        if !preserved {
            sheet = styles.cancel();
        } else if sheets_changed {
            let cursor = history
                .as_ref()
                .map(|position| position.current.as_ref())
                .or(self.history.as_deref());
            sheet = styles.appended(
                &self.previous,
                &tree,
                self.sheets.as_deref(),
                cursor.map(|c| &c.url),
                *encoding,
                &self.page,
            );
        }
        drop(live);
        let images_changed = !self.previous.same_images(&tree) || icons_changed(&tree);
        let mut sheets = self
            .sheets
            .as_ref()
            .filter(|_| preserved)
            .map(BudgetShared::try_clone)
            .transpose()
            .ok()?;
        let mut measure = measure_for(self.fonts.as_ref().as_ref(), self.want, &self.page);
        if self.want.styles && !sheets_changed {
            measure.set_fonts(
                self.page_fonts
                    .as_ref()
                    .map(BudgetShared::try_clone)
                    .transpose()
                    .ok()?,
            );
        }
        let mut want = self.want;
        if images_changed {
            // The replacement set starts its own settlement count.
            want.pictures = 0;
        }
        let refreshed = self
            .refit
            .as_ref()
            .filter(|_| !sheets_changed && !images_changed && self.pictures.is_none())
            .and_then(|(old, _)| {
                pipeline::text_layout(old, &tree, &mut measure, stopped)
                    .ok()
                    .flatten()
            });
        if stopped.load(Ordering::SeqCst) {
            return None;
        }
        let mut page = if let Some(laid) = refreshed {
            pipeline::measured_page(
                tree,
                laid,
                Some(self.markup.try_clone().ok()?),
                sheets.take(),
                stopped,
            )
        } else {
            pipeline::styled_with_pictures(
                tree,
                Some(self.markup.try_clone().ok()?),
                if self.want.styles {
                    sheets.take()
                } else {
                    None
                },
                want,
                &mut measure,
                stopped,
                &self.page,
                self.pictures.as_ref().filter(|_| !images_changed),
                Some(self.retained),
            )
        }
        .ok()?;
        // F9 temporarily suppresses the author's styles. It must still
        // be possible to ask for them again after a mutation.
        if !self.want.styles
            && page.rung == pipeline::Rung::UserAgent
            && page.notes.styles.is_none()
        {
            page.rung = self.rung;
            if !sheets_changed {
                page.notes.omitted = self.omitted;
            }
            page.notes.late = sheets.as_ref().map_or(0, |s| s.tally().late);
            page.sheets = sheets;
        }
        (page.tree.source() == Source::Markup).then_some(Update {
            window,
            controls_only,
            submission,
            passkey,
            direct,
            watch,
            history,
            navigation,
            sockets,
            downloads,
            page: Some(page),
            images_changed,
            sheets_changed,
            sheet,
            prevented,
            next,
            request,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use td_js_web::{TaskPhase, SLOW_TASK_MS};

    #[test]
    fn only_the_active_task_counts_through_its_suspensions() {
        let activity = Activity::new(Instant::now());
        assert!(!activity.slow(u64::MAX));
        activity.phase(TaskPhase::Started);
        let start = activity.started.load(Ordering::Acquire);
        assert!(!activity.slow(start));
        assert!(!activity.slow(start + SLOW_TASK_MS - 1));
        activity.phase(TaskPhase::Suspended);
        assert!(activity.slow(start + SLOW_TASK_MS));
        activity.phase(TaskPhase::Finished);
        assert!(!activity.slow(u64::MAX));
    }
}
