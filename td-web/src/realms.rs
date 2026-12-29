//! A site runs the interpreter. The renderer lends a single document's
//! host to synchronous binding calls for the duration of one job.
use crate::sites::{ChildHost, Document, Handler, Pool};
use std::cell::RefCell;
use std::hash::{BuildHasher, RandomState};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use td_alloc::{Budget, BudgetShared, BudgetVec, Buffer};
use td_js::{Host, StrView, Termination};
use td_js_web::isolate::{Child, Link, Peer, Service};

pub const TRANSPORT: usize = 64 << 20;

pub(crate) struct Server {
    child: Option<Child>,
    epoch: Instant,
}
impl Server {
    pub(crate) fn new() -> Self {
        Self {
            child: None,
            epoch: Instant::now(),
        }
    }
}
struct EngineHost<'a, 'b> {
    epoch: Instant,
    io: &'a mut ChildHost<'b>,
}

impl Host for EngineHost<'_, '_> {
    fn print(&mut self, _: StrView<'_>) {}
    fn allow_compile_strings(&self) -> bool {
        // Relay also requires the page slot and the current command's grant.
        true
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
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.io.cancelled()
    }
}

impl Peer for EngineHost<'_, '_> {
    fn exchange(&mut self, msg: &[u8]) -> Result<&[u8], Termination> {
        self.io.callback(msg).ok_or(Termination::Cancelled)
    }
}

impl Handler for Server {
    fn call(
        &mut self,
        id: u64,
        request: &[u8],
        io: &mut ChildHost<'_>,
        out: &mut BudgetVec<u8>,
    ) -> Option<()> {
        if self.child.is_none() {
            self.child = Some(Child::new(io.budget()).ok()?);
        }
        let mut host = EngineHost {
            epoch: self.epoch,
            io,
        };
        self.child
            .as_mut()?
            .handle(id, request, &mut host, out)
            .ok()
    }
    fn release(&mut self, id: u64) {
        if let Some(child) = &mut self.child {
            child.release(id)
        }
    }
}
pub fn enter() {
    td_web_content::enter(|channel| crate::sites::serve(channel, Server::new()))
}

pub enum Stop {
    Start(Arc<AtomicBool>),
    Task(BudgetShared<AtomicBool>),
}

struct Active {
    key: u64,
    document: Document,
    stop: Stop,
    memory: Budget,
}
thread_local! {
    static TASK:RefCell<Option<Active>>=const{RefCell::new(None)};
    static CHILDREN:RefCell<Option<Pool>>=const{RefCell::new(None)};
}

fn call(key: u64, request: &[u8], callback: &mut Service<'_>) -> Option<Buffer<u8>> {
    TASK.try_with(|slot| {
        let active = slot.try_borrow().ok()?;
        let active = active.as_ref().filter(|a| a.key == key)?;
        let stop: &AtomicBool = match &active.stop {
            Stop::Start(f) => f,
            Stop::Task(f) => f,
        };
        active
            .document
            .call(request, &active.memory, stop, callback)
    })
    .ok()?
}

/// One per render job, including disposal of a background page.
pub struct Reap;
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = CHILDREN.try_with(|slot| {
            if let Ok(current) = slot.try_borrow() {
                if let Some(pool) = current.as_ref() {
                    pool.reap();
                }
            }
        });
    }
}

pub struct Scope;
impl Drop for Scope {
    fn drop(&mut self) {
        let _ = TASK.try_with(|slot| {
            if let Ok(mut active) = slot.try_borrow_mut() {
                active.take();
            }
        });
    }
}

pub struct Route {
    document: Document,
    key: u64,
}
impl Route {
    pub fn open(pool: &Pool, url: &td_url::Url) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let key = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()?;
        CHILDREN
            .try_with(|slot| {
                *slot.try_borrow_mut().ok()? = Some(pool.try_clone()?);
                Some(())
            })
            .ok()??;
        Some(Self {
            key,
            document: pool.open(url)?,
        })
    }
    pub fn observer(&self) -> Option<Document> {
        self.document.try_clone()
    }
    pub fn link(&self) -> Link {
        Link {
            key: self.key,
            call,
        }
    }
    pub fn enter(&self, stop: Stop) -> Option<Scope> {
        TASK.try_with(|slot| {
            let mut current = slot.try_borrow_mut().ok()?;
            if current.is_some() || !self.document.alive() {
                return None;
            }
            *current = Some(Active {
                key: self.key,
                document: self.document.try_clone()?,
                stop,
                memory: Budget::new(TRANSPORT).ok()?,
            });
            Some(Scope)
        })
        .ok()?
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_scope_never_lends_another_tasks_document() {
        let b = Budget::new(1 << 20).unwrap();
        let pool = Pool::new(&b).unwrap();
        let url = td_url::Url::parse("https://a.test/").unwrap();
        let route = Route {
            key: 7,
            document: pool.mock_document(&url).unwrap(),
        };
        let stop = || Stop::Task(BudgetShared::new(&b, AtomicBool::new(false)).unwrap());
        let active = route.enter(stop()).unwrap();
        assert!(route.enter(stop()).is_none());
        assert!(call(8, &[], &mut |_, _| None).is_none());
        assert!(route.document.alive());
        drop(active);
        assert!(call(7, &[], &mut |_, _| None).is_none());
        let scope = route.enter(stop()).unwrap();
        pool.reset();
        assert!(!route.document.alive());
        drop(scope);
        assert!(route.enter(stop()).is_none());
        pool.reap();
    }
}
