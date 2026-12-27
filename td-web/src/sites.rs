//! Bounded renderer-owned site process pool. See SITES.md for the
//! cancellation, ownership and protocol contracts.
mod child;
mod exchange;
mod frame;
#[cfg(test)]
mod tests;

pub use child::{serve, ChildHost, Handler};
use exchange::{Duplex, Exchange};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Mutex, MutexGuard, TryLockError,
};
use std::time::Instant;
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec, Buffer};
use td_url::Url;
use td_web_content::Process;

pub const MAX_BODY: usize = 16 << 20;
pub(crate) const SITES: usize = 4;
pub(crate) const SITE_BYTES: usize = 128 << 20;
const DOCUMENTS: usize = 32;

pub struct Pool(BudgetShared<State>);
pub struct Document(BudgetShared<Route>);

struct State {
    generation: AtomicU64,
    displayed: AtomicU64,
    registry: Mutex<Registry>,
    launch: fn() -> Option<Connection>,
}

impl State {
    fn lock(&self) -> Option<MutexGuard<'_, Registry>> {
        match self.registry.try_lock() {
            Ok(registry) => Some(registry),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(error)) => {
                // The worker survives a browser callback unwinding. Keep
                // counters monotone but never reuse a possibly partial stream.
                let mut registry = error.into_inner();
                registry.sites.clear();
                self.registry.clear_poison();
                Some(registry)
            }
        }
    }
}

struct Registry {
    next: u64,
    sites: BudgetVec<Site>,
}

struct Site {
    opened: u64,
    https: bool,
    host: BudgetString,
    identity: BudgetShared<Identity>,
    docs: BudgetVec<BudgetShared<Entry>>,
    connection: Connection,
}

struct Identity {
    generation: u64,
    live: AtomicBool,
    displayed: AtomicU64,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.identity.live.store(false, Ordering::Release)
    }
}

enum Connection {
    Child(Process),
    #[cfg(test)]
    Mock(std::os::unix::net::UnixStream, bool),
}

impl Connection {
    fn spawn() -> Option<Self> {
        let child = Process::spawn_with_timeouts(frame::POLL, frame::POLL).ok()?;
        child.set_timeout(frame::POLL).ok()?;
        Some(Self::Child(child))
    }

    #[cfg(test)]
    fn thread() -> Option<Self> {
        let (here, there) = std::os::unix::net::UnixStream::pair().ok()?;
        for stream in [&here, &there] {
            stream.set_read_timeout(Some(frame::POLL)).ok()?;
            stream.set_write_timeout(Some(frame::POLL)).ok()?;
        }
        let mut writer = there.try_clone().ok()?;
        std::thread::spawn(move || {
            child::serve_parts(there, &mut writer, crate::realms::Server::new(), || {})
        });
        Some(Self::Mock(here, true))
    }

    fn io(&mut self) -> &mut dyn Duplex {
        match self {
            Self::Child(child) => child,
            #[cfg(test)]
            Self::Mock(stream, _) => stream,
        }
    }
}

struct Route {
    pool: BudgetShared<State>,
    identity: BudgetShared<Identity>,
    entry: BudgetShared<Entry>,
}

struct Entry {
    id: u64,
    released: AtomicBool,
    started: AtomicBool,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.entry.released.store(true, Ordering::Release)
    }
}

impl Registry {
    fn serial(&mut self) -> Option<u64> {
        self.next = self.next.checked_add(1)?;
        Some(self.next)
    }

    fn reap(&mut self, generation: u64) {
        let mut i = 0;
        while let Some(site) = self.sites.get_mut(i) {
            if site.identity.generation != generation || site.reap(&mut self.next).is_none() {
                self.sites.remove(i);
            } else {
                i += 1;
            }
        }
    }

    fn evict(&mut self) -> Option<()> {
        if self.sites.len() == SITES {
            let (index, _) = self.sites.iter().enumerate().min_by_key(|(_, site)| {
                (site.identity.displayed.load(Ordering::Acquire), site.opened)
            })?;
            self.sites.remove(index)?;
        }
        Some(())
    }
}

impl Site {
    fn running(&mut self) -> bool {
        let active = match &mut self.connection {
            Connection::Child(process) => matches!(process.try_wait(), Ok(None)),
            #[cfg(test)]
            Connection::Mock(_, running) => *running,
        };
        if !active {
            self.identity.live.store(false, Ordering::Release);
        }
        self.identity.live.load(Ordering::Acquire)
    }
    fn reap(&mut self, serial: &mut u64) -> Option<()> {
        if !self.running() {
            return None;
        }
        let start = Instant::now();
        while let Some(i) = self
            .docs
            .iter()
            .position(|entry| entry.released.load(Ordering::Acquire))
        {
            let entry = self.docs.remove(i)?;
            if entry.started.load(Ordering::Acquire) {
                *serial = serial.checked_add(1)?;
                exchange::release(
                    self.connection.io(),
                    start,
                    frame::Key {
                        doc: entry.id,
                        serial: *serial,
                    },
                )?;
            }
        }
        Some(())
    }
}

impl Pool {
    pub fn new(memory: &Budget) -> Option<Self> {
        Self::launching(memory, Connection::spawn)
    }

    /// The test executable has no child entry: a thread serves in place
    /// of each process, over the same protocol.
    #[cfg(test)]
    pub fn threaded(memory: &Budget) -> Option<Self> {
        Self::launching(memory, Connection::thread)
    }

    fn launching(memory: &Budget, launch: fn() -> Option<Connection>) -> Option<Self> {
        let sites = td_alloc::BudgetVec::with_capacity(memory, SITES).ok()?;
        Some(Self(
            BudgetShared::new(
                memory,
                State {
                    generation: AtomicU64::new(1),
                    displayed: AtomicU64::new(0),
                    registry: Mutex::new(Registry { next: 0, sites }),
                    launch,
                },
            )
            .ok()?,
        ))
    }
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self(self.0.try_clone().ok()?))
    }

    /// Revoke all routes synchronously, without waiting for a renderer.
    pub fn reset(&self) {
        let _ = self
            .0
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n != 0).then_some(n.wrapping_add(1))
            });
    }

    /// Renderer only, after dropping sessions and changing privacy mode.
    pub fn reap(&self) {
        if let Some(mut registry) = self.0.lock() {
            registry.reap(self.0.generation.load(Ordering::Acquire))
        }
    }

    #[cfg(test)]
    pub(crate) fn mock_document(&self, url: &Url) -> Option<Document> {
        self.open_using(url, || {
            Some(Connection::Mock(
                std::os::unix::net::UnixStream::pair().ok()?.0,
                true,
            ))
        })
    }

    pub fn open(&self, url: &Url) -> Option<Document> {
        self.open_using(url, self.0.launch)
    }

    fn open_using(
        &self,
        url: &Url,
        launch: impl FnOnce() -> Option<Connection>,
    ) -> Option<Document> {
        let mut registry = self.0.lock()?;
        let generation = self.0.generation.load(Ordering::Acquire);
        if generation == 0 {
            return None;
        }
        let memory = self.0.budget();
        registry.reap(generation);
        let id = registry.serial()?;
        if let Some(site) = registry
            .sites
            .iter_mut()
            .find(|site| site.https == url.https && site.host.as_str() == url.destination.host)
        {
            return self.route(id, &site.identity, &mut site.docs);
        }
        let host = BudgetString::copy(memory, &url.destination.host).ok()?;
        let identity = BudgetShared::new(
            memory,
            Identity {
                generation,
                live: AtomicBool::new(true),
                displayed: AtomicU64::new(0),
            },
        )
        .ok()?;
        let mut docs = BudgetVec::new(memory).ok()?;
        let doc = self.route(id, &identity, &mut docs)?;
        registry.evict()?;
        let connection = launch()?;
        if !doc.alive() {
            return None;
        }
        registry
            .sites
            .push_within_capacity(Site {
                opened: id,
                https: url.https,
                host,
                identity,
                docs,
                connection,
            })
            .ok()?;
        Some(doc)
    }
    fn route(
        &self,
        id: u64,
        identity: &BudgetShared<Identity>,
        docs: &mut BudgetVec<BudgetShared<Entry>>,
    ) -> Option<Document> {
        if docs.len() >= DOCUMENTS {
            return None;
        }
        let memory = self.0.budget();
        let entry = BudgetShared::new(
            memory,
            Entry {
                id,
                released: AtomicBool::new(false),
                started: AtomicBool::new(false),
            },
        )
        .ok()?;
        let route = BudgetShared::new(
            memory,
            Route {
                pool: self.0.try_clone().ok()?,
                identity: identity.try_clone().ok()?,
                entry: entry.try_clone().ok()?,
            },
        )
        .ok()?;
        docs.try_push(entry).ok()?;
        let doc = Document(route);
        doc.alive().then_some(doc)
    }
}

impl Document {
    pub fn try_clone(&self) -> Option<Self> {
        Some(Self(self.0.try_clone().ok()?))
    }
    pub fn alive(&self) -> bool {
        self.0.pool.generation.load(Ordering::Acquire) == self.0.identity.generation
            && self.0.identity.live.load(Ordering::Acquire)
            && !self.0.entry.released.load(Ordering::Acquire)
    }
    /// An idle child can exit without any exchange observing EOF.
    /// The window never waits for a task or performs registry cleanup.
    pub fn resumable(&self) -> bool {
        if !self.alive() {
            return false;
        }
        let mut registry = match self.0.pool.registry.try_lock() {
            Ok(registry) => registry,
            Err(TryLockError::WouldBlock) => return self.alive(),
            Err(TryLockError::Poisoned(_)) => return false,
        };
        registry
            .sites
            .iter_mut()
            .find(|s| BudgetShared::ptr_eq(&s.identity, &self.0.identity))
            .is_some_and(Site::running)
            && self.alive()
    }
    /// Called on display. Background execution must not improve recency.
    pub fn touch(&self) {
        if self.alive() {
            if let Ok(previous) =
                self.0
                    .pool
                    .displayed
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            {
                self.0
                    .identity
                    .displayed
                    .fetch_max(previous + 1, Ordering::Release);
            }
        }
    }

    /// Renderer only. Nested callbacks run under the registry lock and
    /// may not recursively drive the pool.
    pub fn call(
        &self,
        request: &[u8],
        memory: &Budget,
        stopped: &AtomicBool,
        callback: impl FnMut(&[u8], &mut BudgetVec<u8>) -> Option<()>,
    ) -> Option<Buffer<u8>> {
        if request.len() > MAX_BODY || stopped.load(Ordering::Acquire) || !self.alive() {
            return None;
        }
        let mut registry = self.0.pool.lock()?;
        let index = registry
            .sites
            .iter()
            .position(|site| BudgetShared::ptr_eq(&site.identity, &self.0.identity))?;
        let exchange = Exchange::new(self, registry.serial()?, stopped);
        let mut site = registry.sites.remove(index)?;
        // Only a fully consumed terminal frame permits another call.
        let result = exchange
            .call(site.connection.io(), request, memory, callback)?
            .filter(|_| self.alive() && !stopped.load(Ordering::Acquire));
        registry.sites.push_within_capacity(site).ok()?;
        if result.is_none() {
            self.0.entry.released.store(true, Ordering::Release)
        }
        result
    }
}
