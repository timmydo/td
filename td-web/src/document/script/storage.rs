//! Only the renderer takes the backend lock. The window revokes a tab
//! or requests a clear even while a page's task is running.
use super::{AtomicBool, Budget, BudgetShared, Mutex, Ordering, Renderer};
use crate::{document::Dropped, tabs::MAX_TABS};
use td_js_web::{script::Step, Storage};

const STORAGE: usize = 16 << 20;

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
    tabs: [Option<BudgetShared<AtomicBool>>; MAX_TABS],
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
                            tabs: std::array::from_fn(|_| None),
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

    /// Queue one exact origin on the active backend. Take the profile
    /// writer before publishing so an older task cannot restore its image.
    pub fn clear_origin(
        &self,
        origin: td_alloc::BudgetString,
        profile: Option<&crate::profile::Profile>,
        renderer: &Renderer,
    ) -> Result<crate::profile::Forgetting, &'static str> {
        let mut txn = profile.map(|p| p.writing());
        if let Some(txn) = txn.as_mut() {
            txn.remove(&crate::profile::DATABASES, origin.as_bytes());
        }
        if let Some(backend) = &self.active {
            let mut pending = backend.pending.lock().map_err(|_| "storage unavailable")?;
            if pending.is_some() {
                return Err("storage busy, try again");
            }
            *pending = Some(origin);
        }
        let outcome = match txn {
            // Deleted databases may still appear in older log records.
            Some(txn) => txn.commit_and_rewrite(),
            _ => crate::profile::Forgetting::Done,
        };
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
        for i in 0..MAX_TABS {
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
    disabled: &'a AtomicBool,
    profile: &'a crate::profile::Profile,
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
        let txn = self.profile.writing();
        if self.clearing(origin) {
            return Err(td_js::Termination::Cancelled);
        }
        if self.disabled.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(image) = txn.get(&crate::profile::DATABASES, origin.as_bytes()) {
            out.try_extend_from_slice(image)?;
        }
        Ok(())
    }
    fn write(&self, origin: &str, image: &[u8]) -> bool {
        let mut txn = self.profile.writing();
        // Hold the same writer as Forget before checking the flags.
        if self.clearing(origin) {
            return false;
        }
        if self.disabled.load(Ordering::Acquire) {
            return true;
        }
        let table = &crate::profile::DATABASES;
        let key = origin.as_bytes();
        if image.is_empty() {
            txn.remove(table, key);
        } else {
            if txn.get(table, key) == Some(image) {
                return true;
            }
            txn.put(table, key, image);
            let (n, bytes) = txn.usage(table);
            if n > table.rows || bytes > table.bytes {
                return false;
            }
        }
        txn.commit().is_ok()
    }
}

impl Grant {
    pub(super) fn disk(&self) -> Option<Disk<'_>> {
        let (profile, disabled) = self.cookies.database_profile()?;
        Some(Disk {
            profile,
            disabled,
            backend: &self.backend,
        })
    }

    pub(crate) fn enable_history(&mut self, budget: &Budget, fragment: Option<&str>) {
        if let Some(name) = fragment {
            if name.len() > td_url::MAX_URL {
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

    pub(super) fn with<T>(&self, run: impl FnOnce(&mut Storage, u64) -> Option<T>) -> Option<T> {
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
                let i = data.tabs.iter().position(Option::is_none)?;
                *data.tabs.get_mut(i)? = Some(self.tab.try_clone().ok()?);
                i
            }
        };
        run(&mut data.storage, index as u64)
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
        let profile =
            crate::profile::open_at(&dir.path().join("profile"), &dir.path().join("aside"))
                .unwrap()
                .profile;
        let b = Budget::new(16 << 20).unwrap();
        let backend = Backend {
            pending: Mutex::new(None),
            clear: AtomicBool::new(false),
            forgetting: AtomicBool::new(false),
            data: Mutex::new(Data {
                storage: Storage::new(&b).unwrap(),
                tabs: std::array::from_fn(|_| None),
            }),
        };
        let disabled = AtomicBool::new(false);
        let disk = Disk {
            disabled: &disabled,
            profile: &profile,
            backend: &backend,
        };
        let origin = "https://a.test";
        let mut out = td_alloc::BudgetVec::new(&b).unwrap();
        assert!(disk.write(origin, b"first"));
        assert!(!disk.write(origin, &vec![0; 1 << 20]));
        assert!(disk.write("https://b.test", b"other"));
        disk.read(origin, &mut out).unwrap();
        assert_eq!(out.as_slice(), b"first");
        *backend.pending.lock().unwrap() = Some(td_alloc::BudgetString::copy(&b, origin).unwrap());
        assert!(!disk.write(origin, b"stale"));
        assert!(disk.read(origin, &mut out).is_err());
        assert!(disk.write("https://b.test", b"other"));
        backend.sweep();
        backend.forgetting.store(true, Ordering::Release);
        disabled.store(true, Ordering::Release);
        assert!(disk.read(origin, &mut out).is_err());
        assert!(!disk.write(origin, b"late"));
        backend.clear.store(true, Ordering::Release);
        backend.forgetting.store(false, Ordering::Release);
        assert!(!disk.write(origin, b"late"));
        backend.sweep();
        disabled.store(true, Ordering::Release);
        out.clear();
        disk.read(origin, &mut out).unwrap();
        assert!(out.is_empty());
        assert!(disk.write(origin, b"lost"));
        disabled.store(false, Ordering::Release);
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
