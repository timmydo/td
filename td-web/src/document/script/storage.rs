//! Only the renderer takes the backend lock. The window revokes a tab
//! or requests a clear even while a page's task is running.
use super::{AtomicBool, Budget, BudgetShared, Mutex, Ordering, Renderer};
use crate::{
    document::Dropped,
    origins::{Kept, Origins},
};
use td_js_web::{script::Step, Storage};

/// What sites' storage takes in memory, of the pages' own: a half for what
/// is held, and beside it one origin's databases, their image and a new
/// value of one as it is committed.
const STORAGE: usize = 5 * td_js_web::DATABASE_BYTES;

#[derive(Default)]
pub struct Window {
    sites: Option<crate::sites::Pool>,
    active: Option<BudgetShared<Backend>>,
    aside: Option<BudgetShared<Backend>>,
}

/// A tab's lifetime spans all of its pages, including time parked.
/// Closing a tab revokes all its grants even if a render job still runs.
pub struct Tab(BudgetShared<AtomicBool>);
impl Drop for Tab {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct Grant {
    pub(super) sites: Option<crate::sites::Pool>,
    pub(crate) navigation: Option<std::sync::Arc<AtomicBool>>,
    pub(crate) activity: BudgetShared<super::Activity>,
    pub(crate) history: bool,
    pub(crate) fragment: Option<td_alloc::BudgetString>,
    pub(crate) policy: Option<td_js_web::script::Policy>,
    pub(crate) other_scripts: bool,
    /// The page's, for its `scripts`.
    pub(crate) tally: Option<crate::blocking::Tally>,
    /// Those of the session this one is for.
    pub(super) scripts: Option<crate::blocking::Scripts>,
    pub(super) cookies: crate::cookies::Shared,
    tab: BudgetShared<AtomicBool>,
    backend: BudgetShared<Backend>,
}

pub struct Backend {
    pending: Mutex<Option<td_alloc::BudgetString>>,
    clear: AtomicBool,
    forgetting: AtomicBool,
    data: Mutex<Data>,
}

struct Data {
    storage: Storage,
    /// The `visits` whose open origins the disk's store was told.
    told: u64,
    /// Each tab that has used storage, at the number its areas are under.
    tabs: td_alloc::BudgetVec<Option<BudgetShared<AtomicBool>>>,
}

impl Window {
    /// Have a page's scripts run as every real build has them.
    #[cfg(test)]
    pub fn isolate(&mut self, root: &Budget) {
        self.sites = crate::sites::Pool::threaded(root);
        assert!(self.sites.is_some());
    }

    pub fn grant(
        &mut self,
        root: &Budget,
        tab: &mut Option<Tab>,
        cookies: &crate::cookies::Shared,
        epoch: std::time::Instant,
    ) -> Option<Grant> {
        // Unless a test isolates, it runs scripts itself. The compositor
        // suite drives the shipping executable with live processes.
        let sites = if cfg!(test) && self.sites.is_none() {
            None
        } else {
            if self.sites.is_none() {
                self.sites = Some(crate::sites::Pool::new(root)?);
            }
            Some(self.sites.as_ref()?.try_clone()?)
        };
        if self.active.is_none() {
            let b = root.child(STORAGE).ok()?;
            let storage = Storage::new(&b).ok()?;
            self.active = Some(
                BudgetShared::new(
                    &b,
                    Backend {
                        pending: Mutex::new(None),
                        clear: AtomicBool::new(false),
                        forgetting: AtomicBool::new(false),
                        data: Mutex::new(Data {
                            storage,
                            told: 0,
                            tabs: td_alloc::BudgetVec::new(&b).ok()?,
                        }),
                    },
                )
                .ok()?,
            );
        }
        let backend = self.active.as_ref()?;
        if tab.is_none() {
            *tab = Some(Tab(BudgetShared::new(
                backend.budget(),
                AtomicBool::new(true),
            )
            .ok()?));
        }
        Some(Grant {
            sites,
            navigation: None,
            activity: BudgetShared::new(root, super::Activity::new(epoch)).ok()?,
            history: false,
            fragment: None,
            policy: None,
            other_scripts: false,
            tally: None,
            scripts: None,
            cookies: cookies.try_clone().ok()?,
            backend: backend.try_clone().ok()?,
            tab: tab.as_ref()?.0.try_clone().ok()?,
        })
    }

    /// A queued cleanup is an optimization. The next access always
    /// applies the flags first, even if the renderer lane was full.
    pub fn sweep(&self, renderer: &Renderer) {
        if let Some(backend) = self.active.as_ref().and_then(|b| b.try_clone().ok()) {
            renderer.let_go(Dropped::Storage(backend));
        }
    }

    pub fn forgetting(&self, active: bool) {
        for backend in self.active.iter().chain(self.aside.iter()) {
            backend.forgetting.store(active, Ordering::Release);
        }
    }

    /// Queue one exact origin on the active backend. Take the disk's
    /// store before publishing so an older task cannot restore its image.
    pub fn clear_origin(
        &self,
        origin: td_alloc::BudgetString,
        profile: Option<&crate::profile::Profile>,
        renderer: &Renderer,
    ) -> Result<crate::profile::Forgetting, &'static str> {
        // Held until the origin is pending and its file gone, so that no
        // older task writes it again.
        let mut held = profile
            .and_then(|p| p.origins())
            .map(|origins| origins.held());
        if let Some(backend) = &self.active {
            let mut pending = backend.pending.lock().map_err(|_| "storage unavailable")?;
            if pending.is_some() {
                return Err("storage busy, try again");
            }
            *pending = Some(origin.try_clone().map_err(|_| "storage busy, try again")?);
        }
        let outcome = match profile {
            Some(profile) => profile.forget_origin(held.as_mut(), origin.as_str()),
            None => crate::profile::Forgetting::Done,
        };
        drop(held);
        self.sweep(renderer);
        Ok(outcome)
    }

    pub fn clear(&self, renderer: &Renderer) {
        for backend in self.active.iter().chain(self.aside.iter()) {
            backend.clear.store(true, Ordering::Release);
            if let Ok(handle) = backend.try_clone() {
                renderer.let_go(Dropped::Storage(handle));
            }
        }
    }

    pub(crate) fn revoke_sites(&self, renderer: &Renderer) {
        if let Some(sites) = &self.sites {
            sites.reset();
            if let Some(pool) = sites.try_clone() {
                renderer.let_go(Dropped::Sites(pool));
            }
        }
    }

    /// All the window's tabs have been closed before changing mode.
    pub fn change_mode(&mut self, private: bool, renderer: &Renderer) {
        if private {
            self.sweep(renderer);
            self.aside = self.active.take();
        } else {
            if let Some(backend) = self.active.take() {
                backend.clear.store(true, Ordering::Release);
                renderer.let_go(Dropped::Storage(backend));
            }
            self.active = self.aside.take();
        }
    }
}

impl Backend {
    fn lock(&self) -> Option<std::sync::MutexGuard<'_, Data>> {
        let mut data = self.data.lock().ok()?;
        if self.forgetting.load(Ordering::Acquire) {
            return None;
        }
        for i in 0..data.tabs.len() {
            let slot = data.tabs.get_mut(i)?;
            if slot.as_ref().is_some_and(|t| !t.load(Ordering::Acquire)) {
                *slot = None;
                data.storage.close_tab(i as u64);
            }
        }
        let pending = self.pending.lock().ok()?.take();
        if self.clear.swap(false, Ordering::AcqRel) {
            data.storage.clear();
        } else if let Some(origin) = pending {
            data.storage.clear_origin(origin.as_str());
        }
        Some(data)
    }

    pub fn sweep(&self) {
        drop(self.lock());
    }
}

pub(super) struct Disk<'a> {
    origins: &'a Origins,
    backend: &'a Backend,
}
impl Disk<'_> {
    fn clearing(&self, origin: &str) -> bool {
        self.backend.forgetting.load(Ordering::Acquire)
            || self.backend.clear.load(Ordering::Acquire)
            || self.backend.pending.lock().map_or(true, |pending| {
                pending.as_ref().is_some_and(|s| s.as_str() == origin)
            })
    }
}

impl td_js_web::Databases for Disk<'_> {
    fn read(
        &self,
        origin: &str,
        out: &mut td_alloc::BudgetVec<u8>,
    ) -> Result<(), td_js::Termination> {
        let mut held = self.origins.held();
        if self.clearing(origin) {
            return Err(td_js::Termination::Cancelled);
        }
        held.read(origin, out).map_err(|e| match e.kind() {
            std::io::ErrorKind::OutOfMemory => td_js::Termination::OutOfMemory,
            _ => td_js::Termination::Cancelled,
        })
    }
    fn write(&self, origin: &str, image: &[u8]) -> bool {
        // Hold the store as Forget does before checking the flags.
        let mut held = self.origins.held();
        if self.clearing(origin) {
            return false;
        }
        if image.is_empty() {
            return held.delete(origin).is_ok();
        }
        held.write(origin, image) == Kept::Yes
    }
    fn full(&self, origin: &str) {
        self.origins.held().full(origin);
    }
}

impl Grant {
    pub(super) fn disk(&self) -> Option<Disk<'_>> {
        Some(Disk {
            origins: self.cookies.origins()?,
            backend: &self.backend,
        })
    }

    pub(crate) fn enable_history(&mut self, budget: &Budget, fragment: Option<&str>) {
        if let Some(name) = fragment {
            if name.len() > crate::address::MAX_URL {
                return;
            }
            let Ok(initial) = td_alloc::BudgetString::copy(budget, name) else {
                return;
            };
            self.fragment = Some(initial);
        }
        self.history = true;
    }

    // Preparation has applied every policy. The live session keeps
    // only its resulting permissions and the storage handles.
    pub(super) fn for_session(&self) -> Option<Self> {
        Some(Self {
            sites: match &self.sites {
                Some(s) => Some(s.try_clone()?),
                None => None,
            },
            navigation: self.navigation.as_ref().map(std::sync::Arc::clone),
            activity: self.activity.try_clone().ok()?,
            history: self.history,
            fragment: self
                .fragment
                .as_ref()
                .map(td_alloc::BudgetString::try_clone)
                .transpose()
                .ok()?,
            policy: None,
            other_scripts: self.other_scripts,
            tally: None,
            scripts: match &self.tally {
                Some(tally) => Some(crate::blocking::Scripts(tally.try_clone().ok()?)),
                None => None,
            },
            cookies: self.cookies.try_clone().ok()?,
            tab: self.tab.try_clone().ok()?,
            backend: self.backend.try_clone().ok()?,
        })
    }

    pub(super) fn told(&self) -> Option<&crate::blocking::Tally> {
        self.scripts.as_ref().map(|scripts| &scripts.0)
    }

    /// Counts the scripts of a page shown without, as `document` has them,
    /// where they were not read to run.
    pub fn unread(&self, document: &td_html::document::Document) {
        if let Some(scripts) = self.tally.as_ref().map(|tally| tally.scripts()) {
            if !scripts.is_read() {
                scripts.step(Step::Found(td_js_web::script::elements(document)));
                scripts.end();
            }
        }
    }

    /// Tells the disk's store which origins tabs have open, when that may
    /// have changed.
    fn tell_open(&self, data: &mut Data) {
        if data.told == data.storage.visits() {
            return;
        }
        data.told = data.storage.visits();
        if let Some(origins) = self.cookies.origins() {
            origins.held().open_now(data.storage.open());
        }
    }

    pub(crate) fn with<T>(&self, run: impl FnOnce(&mut Storage, u64) -> Option<T>) -> Option<T> {
        let mut data = self.backend.lock()?;
        if !self.tab.load(Ordering::Acquire) {
            return None;
        }
        let index = match data.tabs.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|t| BudgetShared::ptr_eq(t, &self.tab))
        }) {
            Some(i) => i,
            None => {
                let tab = self.tab.try_clone().ok()?;
                match data.tabs.iter().position(Option::is_none) {
                    Some(i) => {
                        *data.tabs.get_mut(i)? = Some(tab);
                        i
                    }
                    None => {
                        data.tabs.try_push(Some(tab)).ok()?;
                        data.tabs.len().checked_sub(1)?
                    }
                }
            }
        };
        // Before it runs too: a tab closed since protects nothing more.
        self.tell_open(&mut data);
        let result = run(&mut data.storage, index as u64);
        self.tell_open(&mut data);
        result
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_page_whose_scripts_were_not_read_counts_those_it_is_shown_without() {
        let root = Budget::new(64 << 20).unwrap();
        let cookies = crate::cookies::Cookies::shared(&root, &root).unwrap();
        let grant = Window::default().grant(&root, &mut None, &cookies, std::time::Instant::now());
        let mut grant = grant.unwrap();
        let tally = crate::blocking::Tally::new(&root).unwrap();
        grant.tally = Some(tally.try_clone().unwrap());
        let markup = "<script>1</script><script src=/a.js></script><script></script>
            <p><noscript><script src=/b.js></script></noscript>";
        let document = td_html::document::parse(markup).unwrap();
        // Read, then given up: the count is not taken again.
        for already in [false, true] {
            if already {
                tally.scripts().step(Step::Found(1));
            }
            grant.unread(&document);
            drop(grant.for_session());
            assert_eq!(tally.told(), if already { 1 } else { 2 });
        }
    }

    #[test]
    fn database_writes_are_atomic_and_clearing_beats_an_old_grant() {
        use td_js_web::Databases;
        let dir = td_fs::TempDir::new("td-web-database").unwrap();
        let origins = Origins::open(dir.path(), |_, _| false).unwrap();
        let b = Budget::new(32 << 20).unwrap();
        let backend = Backend {
            pending: Mutex::new(None),
            clear: AtomicBool::new(false),
            forgetting: AtomicBool::new(false),
            data: Mutex::new(Data {
                storage: Storage::new(&b).unwrap(),
                told: 0,
                tabs: td_alloc::BudgetVec::new(&b).unwrap(),
            }),
        };
        let disk = Disk {
            origins: &origins,
            backend: &backend,
        };
        let origin = "https://a.test";
        let mut out = td_alloc::BudgetVec::new(&b).unwrap();
        assert!(disk.write(origin, b"first"));
        assert!(!disk.write(origin, &vec![0; td_js_web::DATABASE_BYTES + 1]));
        assert!(disk.write("https://b.test", b"other"));
        disk.read(origin, &mut out).unwrap();
        assert_eq!(out.as_slice(), b"first");
        *backend.pending.lock().unwrap() = Some(td_alloc::BudgetString::copy(&b, origin).unwrap());
        assert!(!disk.write(origin, b"stale"));
        assert!(disk.read(origin, &mut out).is_err());
        assert!(disk.write("https://b.test", b"other"));
        backend.sweep();
        backend.forgetting.store(true, Ordering::Release);
        assert!(disk.read(origin, &mut out).is_err());
        assert!(!disk.write(origin, b"late"));
        backend.clear.store(true, Ordering::Release);
        backend.forgetting.store(false, Ordering::Release);
        assert!(!disk.write(origin, b"late"));
        backend.sweep();
        out.clear();
        disk.read(origin, &mut out).unwrap();
        assert_eq!(out.as_slice(), b"first");
        // Refused by the disk, the page hears so and has it still.
        let was = origins.stick(origin);
        assert!(!disk.write(origin, b""));
        crate::origins::tests::unstick(dir.path(), origin, &was);
        out.clear();
        disk.read(origin, &mut out).unwrap();
        assert_eq!(out.as_slice(), b"first");
        assert!(disk.write(origin, b""));
        out.clear();
        disk.read(origin, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn full_backend_falls_back_to_the_original_document() {
        let root = Budget::new(64 << 20).unwrap();
        let mut window = Window::default();
        let mut tab = None;
        let grant = window
            .grant(
                &root,
                &mut tab,
                &crate::fetch::tests::jar(),
                std::time::Instant::now(),
            )
            .unwrap();
        let b = grant.backend.budget();
        let _held = b.charge(b.limit() - b.used()).unwrap();
        let doc = crate::document::Document::from_reply(
            td_url::Url::parse("https://example.org/page").unwrap(),
            200,
            (Some("text/html"), None, false, Some(&grant)),
            b"<title>before</title><script>localStorage.x='new'</script>".to_vec(),
            crate::made::WANT,
            None,
            &AtomicBool::new(false),
            &root,
            &mut crate::document::Delivery::default(),
            None,
        )
        .unwrap()
        .ok()
        .unwrap();
        assert!(doc.script.is_none());
        assert_eq!(doc.title.as_deref(), Some("before"));
    }

    #[test]
    fn a_stale_navigation_cannot_reclaim_a_reused_slot() {
        let root = Budget::new(32 << 20).unwrap();
        let mut window = Window::default();
        let mut tab = None;
        let stale = window
            .grant(
                &root,
                &mut tab,
                &crate::fetch::tests::jar(),
                std::time::Instant::now(),
            )
            .unwrap();
        assert_eq!(stale.with(|_, id| Some(id)), Some(0));
        tab = None;
        let live = window
            .grant(
                &root,
                &mut tab,
                &crate::fetch::tests::jar(),
                std::time::Instant::now(),
            )
            .unwrap();
        assert_eq!(live.with(|_, id| Some(id)), Some(0));
        assert_eq!(stale.with(|_, id| Some(id)), None);
    }
}
