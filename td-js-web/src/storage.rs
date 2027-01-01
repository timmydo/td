//! Host-owned Web Storage. One backend per ordinary run or private window.
use super::{dom::check, session::Prepared, PageHost, Session};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_html::document::{Document, NodeId};
use td_js::{Binding, BindingError, EngineOptions, Fault, Host, Reply, StrView, Termination};

mod durable;
use durable::Commit;
pub use durable::{Databases, DATABASE_BYTES};

/// The text an origin's localStorage and sessionStorages hold together, in
/// UTF-16 units: 5 MiB, what pages expect of other browsers.
const MAX_UNITS: usize = (5 << 20) / 2;

pub struct Storage {
    origins: BudgetVec<Origin>,
    /// The page starts so far: the latest of a tab's names what it has open.
    visits: u64,
}

struct Origin {
    name: BudgetString,
    /// Of `local` and the tabs' areas; `databases` counts its own.
    units: usize,
    local: Area,
    databases: Area,
    /// Whether the host keeps `databases`, so that they can be let go here.
    kept: bool,
    /// Whether `databases` holds them; if not, they are read when used.
    loaded: bool,
    generation: u64,
    tabs: BudgetVec<Tab>,
}

struct Tab {
    id: u64,
    visit: u64,
    grant: BudgetShared<()>,
    session: Area,
}

struct Area {
    entries: BudgetVec<Entry>,
    units: usize,
}

struct Entry {
    key: BudgetVec<u16>,
    value: BudgetVec<u16>,
}

/// Only this session may exercise its tab's grant. Neither identity
/// nor the backing tables enter the script heap.
pub struct StoredSession {
    inner: Session,
    grant: BudgetShared<()>,
}

struct Access<'a> {
    origin: &'a str,
    host: &'a mut dyn PageHost,
    local: &'a mut Area,
    databases: &'a mut Area,
    loaded: &'a mut bool,
    generation: &'a mut u64,
    session: &'a mut Area,
    units: &'a mut usize,
}

// Failure to admit a smaller buffer leaves the original intact.
fn compact<T>(v: &mut BudgetVec<T>) {
    if v.capacity() == 0 || v.len() > v.capacity() / 4 {
        return;
    }
    if let Ok(smaller) = td_alloc::BudgetVec::with_capacity(v.budget(), v.len()) {
        for item in core::mem::replace(v, smaller) {
            // Exactly the old length was reserved above.
            let _ = v.push_within_capacity(item);
        }
    }
}

fn valid_origin(origin: &str) -> bool {
    // Only the canonical scheme, host and optional port name a store.
    td_url::Url::parse(origin).is_ok_and(|url| url.origin() == origin)
}

impl Storage {
    /// Supply a dedicated budget independent of any individual page.
    pub fn new(memory: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            origins: BudgetVec::new(memory)?,
            visits: 0,
        })
    }

    /// The caller grants the document's canonical HTTP(S) URL origin
    /// and tab identity. Never derive either from page contents.
    pub fn load(
        &mut self,
        origin: &str,
        tab: u64,
        markup: &str,
        script: &Budget,
        options: EngineOptions,
        host: &mut dyn PageHost,
    ) -> Result<Option<StoredSession>, Termination> {
        check(host)?;
        if !valid_origin(origin) {
            return Ok(None);
        }
        let Some(page) = Session::prepare(markup, script, host)? else {
            return Ok(None);
        };
        self.start(origin, tab, page, options, host)
    }

    /// Grant storage to an already prepared document with an origin
    /// and tab supplied exclusively by the caller.
    pub fn start(
        &mut self,
        origin: &str,
        tab: u64,
        page: Prepared,
        options: EngineOptions,
        host: &mut dyn PageHost,
    ) -> Result<Option<StoredSession>, Termination> {
        self.start_inner(origin, tab, page, options, host, None)
    }

    /// Grant storage and a bounded fetch outbox. The host remains
    /// responsible for resolution, policy and transport on every hop.
    pub fn start_with_fetch(
        &mut self,
        origin: &str,
        tab: u64,
        page: Prepared,
        options: EngineOptions,
        host: &mut dyn PageHost,
        queue: &Budget,
    ) -> Result<Option<StoredSession>, Termination> {
        self.start_inner(origin, tab, page, options, host, Some(queue))
    }

    fn start_inner(
        &mut self,
        origin: &str,
        tab: u64,
        page: Prepared,
        options: EngineOptions,
        host: &mut dyn PageHost,
        queue: Option<&Budget>,
    ) -> Result<Option<StoredSession>, Termination> {
        check(host)?;
        if !valid_origin(origin) {
            return Ok(None);
        }
        let mut index = None;
        for (i, o) in self.origins.iter().enumerate() {
            check(host)?;
            if o.name.as_str() == origin {
                index = Some(i);
                break;
            }
        }
        // Room is made before what is read takes it.
        self.trim(index.unwrap_or(usize::MAX));
        let new_origin = index.is_none();
        let i = index.unwrap_or(self.origins.len());
        if new_origin {
            let b = self.origins.budget();
            let (databases, generation) = durable::restore(b, origin, host)?;
            self.origins.try_push(Origin {
                name: BudgetString::copy(b, origin)?,
                units: 0,
                local: Area::new(b)?,
                databases,
                kept: host.databases().is_some(),
                loaded: true,
                generation,
                tabs: BudgetVec::new(b)?,
            })?;
        }
        self.visits += 1;
        let visit = self.visits;
        self.trim(i);
        let o = self.origins.get_mut(i).ok_or(Fault::Corrupt)?;
        let previous = o.tabs.len();
        o.kept = host.databases().is_some();
        let result = o.load((tab, visit), page, options, host, queue);
        // A stopped task may have written data that a later page should see.
        if result.is_err() {
            if o.tabs.len() > previous
                && o.tabs.last().is_some_and(|t| t.session.entries.is_empty())
            {
                o.tabs.pop();
                compact(&mut o.tabs);
            }
            if new_origin
                && o.tabs.is_empty()
                && o.local.entries.is_empty()
                && o.databases.entries.is_empty()
            {
                self.origins.pop();
                compact(&mut self.origins);
            }
        }
        result.map(Some)
    }

    /// The origins tabs have open: of each tab, that of the latest page
    /// started in it.
    pub fn open(&self) -> impl Iterator<Item = &str> {
        self.origins
            .iter()
            .filter(|o| o.tabs.iter().any(|t| self.latest(t)))
            .map(|o| o.name.as_str())
    }

    fn latest(&self, tab: &Tab) -> bool {
        self.origins
            .iter()
            .flat_map(|o| o.tabs.iter())
            .all(|t| t.id != tab.id || t.visit <= tab.visit)
    }

    /// How often a page was started or a tab closed: `open` answers alike
    /// between two.
    pub fn visits(&self) -> u64 {
        self.visits
    }

    /// Databases the host keeps are held here for speed. Past half the
    /// memory, those of every origin but the running one are let go and
    /// read again when used.
    fn trim(&mut self, running: usize) {
        let b = self.origins.budget();
        if b.used() <= b.limit() / 2 {
            return;
        }
        for (i, o) in self.origins.iter_mut().enumerate() {
            if i != running && o.kept && o.loaded {
                o.let_go();
            }
        }
    }

    /// Invalidate all grants for this tab before its id is reused.
    pub fn close_tab(&mut self, tab: u64) {
        self.visits += 1;
        for i in (0..self.origins.len()).rev() {
            let Some(o) = self.origins.get_mut(i) else {
                continue;
            };
            if let Some(j) = o.tabs.iter().position(|t| t.id == tab) {
                if let Some(t) = o.tabs.remove(j) {
                    o.units -= t.session.units;
                    compact(&mut o.tabs);
                }
            }
            if o.tabs.is_empty() && o.kept {
                o.let_go();
            }
            if o.tabs.is_empty() && o.local.entries.is_empty() && o.databases.entries.is_empty() {
                self.origins.remove(i);
            }
        }
        compact(&mut self.origins);
    }

    /// Forget all data while keeping the current pages' grants valid.
    pub fn clear(&mut self) {
        self.clear_matching(None);
    }

    /// Forget one serialized origin without revoking the tabs that use it.
    pub fn clear_origin(&mut self, origin: &str) {
        self.clear_matching(Some(origin));
    }

    fn clear_matching(&mut self, origin: Option<&str>) {
        for i in (0..self.origins.len()).rev() {
            let Some(o) = self.origins.get_mut(i) else {
                continue;
            };
            if origin.is_some_and(|name| name != o.name.as_str()) {
                continue;
            }
            if o.tabs.is_empty() {
                self.origins.remove(i);
                continue;
            }
            o.local.clear(&mut o.units);
            // Reads through to the host's from here: they are gone there too.
            let mut units = o.databases.units;
            o.databases.clear(&mut units);
            for t in o.tabs.iter_mut() {
                t.session.clear(&mut o.units);
            }
        }
        compact(&mut self.origins);
    }

    fn access<'a>(
        &'a mut self,
        grant: &BudgetShared<()>,
        host: &'a mut dyn PageHost,
    ) -> Result<Access<'a>, Termination> {
        let mut found = None;
        'origins: for (i, o) in self.origins.iter().enumerate() {
            check(host)?;
            for (j, t) in o.tabs.iter().enumerate() {
                check(host)?;
                if BudgetShared::ptr_eq(&t.grant, grant) {
                    found = Some((i, j));
                    break 'origins;
                }
            }
        }
        let (i, j) = found.ok_or(Termination::Cancelled)?;
        self.trim(i);
        let o = self.origins.get_mut(i).ok_or(Fault::Corrupt)?;
        o.kept = host.databases().is_some();
        Ok(Access {
            origin: &o.name,
            host,
            local: &mut o.local,
            databases: &mut o.databases,
            loaded: &mut o.loaded,
            generation: &mut o.generation,
            session: &mut o.tabs.get_mut(j).ok_or(Fault::Corrupt)?.session,
            units: &mut o.units,
        })
    }
}

impl Origin {
    /// Databases the host keeps: read again when used.
    fn let_go(&mut self) {
        self.loaded = false;
        let mut units = self.databases.units;
        self.databases.clear(&mut units);
    }

    fn load(
        &mut self,
        (tab, visit): (u64, u64),
        page: Prepared,
        options: EngineOptions,
        host: &mut dyn PageHost,
        queue: Option<&Budget>,
    ) -> Result<StoredSession, Termination> {
        let mut index = self.tabs.len();
        for (i, t) in self.tabs.iter().enumerate() {
            check(host)?;
            if t.id == tab {
                index = i;
                break;
            }
        }
        if index == self.tabs.len() {
            let b = self.tabs.budget();
            self.tabs.try_push(Tab {
                id: tab,
                visit,
                grant: BudgetShared::new(b, ())?,
                session: Area::new(b)?,
            })?;
        }
        let t = self.tabs.get_mut(index).ok_or(Fault::Corrupt)?;
        t.visit = visit;
        let grant = t.grant.try_clone()?;
        let mut access = Access {
            origin: &self.name,
            host,
            local: &mut self.local,
            databases: &mut self.databases,
            loaded: &mut self.loaded,
            generation: &mut self.generation,
            session: &mut t.session,
            units: &mut self.units,
        };
        let inner = Session::start(page, options, &mut access, true, queue)?;
        Ok(StoredSession { inner, grant })
    }
}

impl StoredSession {
    /// A terminal session error, excluding recoverable task failures.
    pub fn termination(&self) -> Option<Termination> {
        self.inner.termination()
    }

    fn access<'a>(
        &mut self,
        storage: &'a mut Storage,
        host: &'a mut dyn PageHost,
    ) -> Result<Access<'a>, Termination> {
        storage
            .access(&self.grant, host)
            .map_err(|t| self.inner.stop(t))
    }

    /// Drain the most recent GET request for the browser's own policy checks.
    pub fn take_navigation(&mut self) -> Option<crate::Navigation> {
        self.inner.take_navigation()
    }

    pub fn history(&self) -> Option<crate::HistoryState<'_>> {
        self.inner.history()
    }

    pub fn traverse(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        delta: i32,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.traverse(&mut access, delta)
    }

    pub fn fragment(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        fragment: &str,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.fragment(&mut access, fragment)
    }

    pub fn click(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.click(&mut access, target)
    }

    pub fn click_at(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
        activation: Option<NodeId>,
        data: super::UiEvent,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.click_at(&mut access, target, activation, data)
    }

    pub fn take_window_requests(&mut self) -> super::WindowRequests {
        self.inner.take_window_requests()
    }

    pub fn ui_interest(&self) -> super::UiInterest {
        self.inner.ui_interest()
    }

    pub fn ui_event(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
        kind: super::UiKind,
        data: super::UiEvent,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.ui_event(&mut access, target, kind, data)
    }

    /// Toggle the attached details element chosen by the browser.
    pub fn disclose(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        owner: NodeId,
    ) -> Result<(), Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.disclose(&mut access, owner)
    }

    /// Scheduling hint only. The browser still verifies the image source.
    pub fn observes_images(&self) -> bool {
        self.inner.observes_images()
    }

    /// Report one same-origin image result approved by the browser.
    pub fn image_event(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        node: NodeId,
        loaded: bool,
    ) -> Result<(), Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.image_event(&mut access, node, loaded)
    }

    /// Report a settled stylesheet link after the browser checks its
    /// identity and the same-origin or CORS grant for the request.
    pub fn sheet_event(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        node: NodeId,
        loaded: bool,
    ) -> Result<(), Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.sheet_event(&mut access, node, loaded)
    }

    /// Public values from a completed task, as for Session::control.
    pub fn control(&self, target: NodeId) -> Option<super::Control<'_>> {
        self.inner.control(target)
    }

    pub fn edited_text(&self, target: NodeId) -> bool {
        self.inner.edited_text(target)
    }

    pub fn take_passkey(&mut self) -> Option<crate::PasskeyRequest> {
        self.inner.take_passkey()
    }

    pub fn finish_passkey(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        reply: Option<crate::PasskeyResponse<'_>>,
    ) -> Result<Option<NodeId>, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.finish_passkey(&mut access, reply)
    }

    /// See `Session::take_submission`.
    pub fn take_submission(&mut self) -> Option<crate::FormRequest> {
        self.inner.take_submission()
    }

    /// Restore only the browser-selected public controls.
    pub fn reset_controls(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        selected: impl FnMut(NodeId) -> bool,
    ) -> Result<(), Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.reset_controls(&mut access, selected)
    }

    /// The host filters private or reserved input before dispatch.
    pub fn keyboard(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
        key: super::KeyEvent<'_>,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.keyboard(&mut access, target, key)
    }

    pub fn input(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
        value: super::Control<'_>,
        data: Option<&str>,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.input(&mut access, target, value, data)
    }

    pub fn change(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        target: NodeId,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.change(&mut access, target)
    }

    pub fn take_worker(&mut self) -> Option<super::WorkerRequest> {
        self.inner.take_worker()
    }

    pub fn deliver_worker(
        &mut self,
        request: &super::WorkerRequest,
        source: Option<&str>,
    ) -> Result<bool, Termination> {
        self.inner.deliver_worker(request, source)
    }

    pub fn worker_pending(&self) -> bool {
        self.inner.worker_pending()
    }

    pub fn run_worker_slice(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.run_worker_slice(&mut access)
    }

    /// None when idle. While observing, true asks for an initial
    /// sample even without a change to the host's displayed layout.
    pub fn observations(&self) -> Option<bool> {
        self.inner.observations()
    }

    pub fn run_observers(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Result<(), Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.run_observers(&mut access)
    }

    pub fn run_due_timer(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.run_due_timer(&mut access)
    }

    pub fn take_import(&mut self) -> Result<Option<super::ImportRequest>, Termination> {
        self.inner.take_import()
    }

    /// Revalidate the storage grant before running module code.
    pub fn deliver_import(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        request: super::ImportRequest,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.deliver_import(&mut access, request)
    }

    pub fn take_socket(&mut self) -> Option<super::SocketRequest> {
        self.inner.take_socket()
    }
    pub fn take_socket_write(
        &mut self,
        ticket: &super::SocketTicket,
    ) -> Option<super::SocketWrite> {
        self.inner.take_socket_write(ticket)
    }
    pub fn deliver_socket(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        ticket: &super::SocketTicket,
        event: super::SocketEvent<'_>,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.deliver_socket(&mut access, ticket, event)
    }

    /// Take one pending request under a combined storage and fetch grant.
    pub fn take_fetch(&mut self) -> Option<super::FetchRequest> {
        self.inner.take_fetch()
    }

    /// Revalidate the storage grant before running response handlers.
    pub fn deliver_reply(
        &mut self,
        storage: &mut Storage,
        host: &mut dyn PageHost,
        ticket: &super::FetchTicket,
        reply: super::FetchReply<'_>,
    ) -> Result<bool, Termination> {
        let mut access = self.access(storage, host)?;
        self.inner.deliver_reply(&mut access, ticket, reply)
    }

    pub fn next_timer_ms(&self) -> Option<u64> {
        self.inner.next_timer_ms()
    }
    pub fn errors(&self) -> u32 {
        self.inner.errors()
    }
    pub fn acknowledge_layout(&mut self, version: crate::LayoutVersion) -> bool {
        self.inner.acknowledge_layout(version)
    }

    pub fn layout_version(&self) -> Option<crate::LayoutVersion> {
        self.inner.layout_version()
    }

    pub fn canvas(&self, node: NodeId) -> Option<crate::Canvas<'_>> {
        self.inner.canvas(node)
    }

    pub fn dirty(&self) -> bool {
        self.inner.dirty()
    }
    pub fn base(&self) -> Result<Option<BudgetShared<td_url::Url>>, Termination> {
        self.inner.base()
    }

    pub fn snapshot(&mut self, tree: &Budget) -> Result<Document, Termination> {
        self.inner.snapshot(tree)
    }

    pub fn snapshot_over(
        &mut self,
        tree: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, Termination> {
        self.inner.snapshot_over(tree, previous)
    }
}

impl crate::PageHost for Access<'_> {
    fn window_state(&self) -> crate::WindowState {
        self.host.window_state()
    }

    fn scripts(&mut self, step: crate::script::Step) {
        self.host.scripts(step);
    }

    fn left_out(&mut self, why: crate::script::LeftOut, source: Option<&td_url::Url>) {
        self.host.left_out(why, source);
    }

    fn user_agent(&self) -> &'static str {
        self.host.user_agent()
    }

    fn fill_random(&mut self, bytes: &mut [u8]) -> bool {
        self.host.fill_random(bytes)
    }

    fn task_phase(&mut self, phase: crate::TaskPhase) {
        self.host.task_phase(phase);
    }

    fn has_canvas(&self) -> bool {
        self.host.has_canvas()
    }

    fn has_computed_style(&self) -> bool {
        self.host.has_computed_style()
    }
    fn computed_style(
        &mut self,
        view: crate::LayoutSource<'_>,
        node: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<Option<crate::ResolvedStyle<'_>>, Termination> {
        self.host.computed_style(view, node, call)
    }
    fn has_geometry(&self) -> bool {
        self.host.has_geometry()
    }
    fn viewport(&self) -> Option<td_css::conditions::Environment> {
        self.host.viewport()
    }
    fn geometry(
        &mut self,
        view: crate::LayoutSource<'_>,
        node: NodeId,
        call: &mut Binding<'_>,
    ) -> Result<crate::Geometry, Termination> {
        self.host.geometry(view, node, call)
    }
    fn long_address(&mut self, length: crate::address::Length) {
        self.host.long_address(length);
    }
    fn has_history(&self) -> bool {
        self.host.has_history()
    }
    fn initial_fragment(&self) -> Option<&str> {
        self.host.initial_fragment()
    }
}

impl Host for Access<'_> {
    fn wall_time_ms(&mut self) -> i64 {
        self.host.wall_time_ms()
    }
    fn utc_offset_seconds(&self, seconds: i64) -> i32 {
        self.host.utc_offset_seconds(seconds)
    }
    fn time_zone_offsets(&self) -> &[i32] {
        self.host.time_zone_offsets()
    }
    fn now(&mut self) -> u64 {
        self.host.now()
    }
    fn deadline(&self) -> Option<u64> {
        self.host.deadline()
    }
    fn cancelled(&self) -> bool {
        self.host.cancelled()
    }
    fn random_u64(&mut self) -> u64 {
        self.host.random_u64()
    }
    fn print(&mut self, s: StrView<'_>) {
        self.host.print(s)
    }
    fn allow_compile_strings(&self) -> bool {
        self.host.allow_compile_strings()
    }
    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        if call.text(0)?.same(StrView::Latin1(b"cookie")) {
            return self.host.binding(call);
        }
        let mut commit = None;
        let mut units;
        let mut total = &mut *self.units;
        let area = match call.number(1)? {
            0.0 => &mut *self.local,
            1.0 => &mut *self.session,
            2.0 => {
                // Before the restore: it needs none, and one refused would
                // end the script that is to have its error.
                if call.text(2)?.same(StrView::Latin1(b"full")) {
                    if let Some(databases) = self.host.databases() {
                        databases.full(self.origin);
                    }
                    return Ok(Reply::Undefined);
                }
                if !*self.loaded {
                    let memory = self.databases.entries.budget();
                    let (area, generation) = durable::restore(memory, self.origin, self.host)?;
                    *self.databases = area;
                    *self.generation = generation.max(*self.generation);
                    *self.loaded = true;
                }
                // Never reuse a token after deletion or clearing while
                // old connections to this origin might still be live.
                if call.text(2)?.same(StrView::Latin1(b"generation")) {
                    if *self.generation >= (1 << 53) - 1 {
                        return Err(BindingError::Range("Too many databases"));
                    }
                    *self.generation += 1;
                    return Ok(Reply::Number(*self.generation as f64));
                }
                commit = Some(Commit {
                    origin: self.origin,
                    generation: *self.generation,
                });
                units = self.databases.units;
                total = &mut units;
                &mut *self.databases
            }
            _ => return Err(BindingError::Type("Unknown storage area")),
        };
        area.call(self.host, total, call, commit)
    }
}

fn copy(host: &mut dyn Host, b: &Budget, s: StrView<'_>) -> Result<BudgetVec<u16>, Termination> {
    let mut out = td_alloc::BudgetVec::with_capacity(b, s.len())?;
    for (i, unit) in s.units().enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        out.try_push(unit)?;
    }
    Ok(out)
}

impl Area {
    fn new(b: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            entries: BudgetVec::new(b)?,
            units: 0,
        })
    }

    fn clear(&mut self, total: &mut usize) {
        *total -= self.units;
        self.units = 0;
        self.entries.clear();
        compact(&mut self.entries);
    }

    fn find(
        &self,
        host: &mut dyn Host,
        key: StrView<'_>,
        work: &mut u32,
    ) -> Result<Option<usize>, Termination> {
        'keys: for (i, e) in self.entries.iter().enumerate() {
            if i % 1024 == 0 {
                check(host)?;
            }
            *work += 1;
            if key.len() != e.key.len() {
                continue;
            }
            for (j, (a, b)) in key.units().zip(e.key.iter()).enumerate() {
                if j % 1024 == 0 {
                    check(host)?;
                }
                *work += 1;
                if a != *b {
                    continue 'keys;
                }
            }
            return Ok(Some(i));
        }
        Ok(None)
    }

    fn set(
        &mut self,
        host: &mut dyn PageHost,
        total: &mut usize,
        key: StrView<'_>,
        value: StrView<'_>,
        index: Option<usize>,
        commit: Option<Commit<'_>>,
    ) -> Result<bool, Termination> {
        let old = index
            .and_then(|i| self.entries.get(i))
            .map_or(0, |e| key.len() + e.value.len());
        let new = key.len() + value.len();
        // A database's bound is its image's.
        if commit.is_none() && *total - old + new > MAX_UNITS {
            return Ok(false);
        }
        let b = self.entries.budget();
        let value = copy(host, b, value)?;
        let new_key = if index.is_none() {
            let name = copy(host, b, key)?;
            td_alloc::BudgetVec::try_reserve(&mut self.entries, 1)?;
            Some(name)
        } else {
            None
        };
        if let Some(commit) = commit {
            let name = match &new_key {
                Some(k) => k,
                None => {
                    &self
                        .entries
                        .get(index.ok_or(Fault::Corrupt)?)
                        .ok_or(Fault::Corrupt)?
                        .key
                }
            };
            if !commit.save(host, self, index, Some((name, &value)))? {
                return Ok(false);
            }
        }
        if let Some(key) = new_key {
            self.entries
                .push_within_capacity(Entry { key, value })
                .map_err(|_| Fault::Corrupt)?;
        } else {
            self.entries
                .get_mut(index.ok_or(Fault::Corrupt)?)
                .ok_or(Fault::Corrupt)?
                .value = value;
        }
        self.units = self.units - old + new;
        *total = *total - old + new;
        Ok(true)
    }

    fn call(
        &mut self,
        host: &mut dyn PageHost,
        total: &mut usize,
        call: &mut Binding<'_>,
        commit: Option<Commit<'_>>,
    ) -> Result<Reply<'_>, BindingError> {
        let op = call.text(2)?;
        let is = |name: &[u8]| op.same(StrView::Latin1(name));
        if is(b"length") {
            return Ok(Reply::Number(self.entries.len() as f64));
        }
        if is(b"key") {
            let n = call.number(3)?;
            if f64::from(n as u32) != n {
                return Ok(Reply::Null);
            }
            return Ok(self
                .entries
                .get(n as usize)
                .map_or(Reply::Null, |e| Reply::Utf16(&e.key)));
        }
        if is(b"clear") {
            if commit.is_some() {
                return Err(BindingError::Type("Unsupported database operation"));
            }
            call.charge(self.entries.len() as u32);
            self.clear(total);
            return Ok(Reply::Undefined);
        }
        let mut work = 0;
        if is(b"set") {
            let (key, value) = call.texts(3, 4)?;
            let index = self.find(host, key, &mut work)?;
            let result = self.set(host, total, key, value, index, commit);
            call.charge(work);
            return match result {
                Ok(ok) => Ok(Reply::Bool(ok)),
                Err(Termination::OutOfMemory) => Ok(Reply::Bool(false)),
                Err(t) => Err(t.into()),
            };
        }
        let remove = is(b"remove");
        if !remove && !is(b"get") {
            return Err(BindingError::Type("Unknown storage operation"));
        }
        let index = self.find(host, call.text(3)?, &mut work)?;
        call.charge(work);
        if remove {
            if let Some(i) = index {
                if let Some(commit) = commit {
                    match commit.save(host, self, Some(i), None) {
                        Ok(true) => {}
                        Ok(false) | Err(Termination::OutOfMemory) => return Ok(Reply::Bool(false)),
                        Err(t) => return Err(t.into()),
                    }
                }
                call.charge((self.entries.len() - i) as u32);
                let e = self
                    .entries
                    .remove(i)
                    .ok_or(Termination::Fault(Fault::Corrupt))?;
                let old = e.key.len() + e.value.len();
                *total -= old;
                self.units -= old;
                drop(e);
                if self.entries.len() <= self.entries.capacity() / 4 {
                    call.charge(self.entries.len() as u32);
                    compact(&mut self.entries);
                }
            }
            return Ok(if commit.is_some() {
                Reply::Bool(true)
            } else {
                Reply::Undefined
            });
        }
        Ok(index
            .and_then(|i| self.entries.get(i))
            .map_or(Reply::Null, |e| Reply::Utf16(&e.value)))
    }
}
