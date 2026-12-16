//! One immutable process observation, retaining its shared identity versions.
use crate::budget::{Budget, Charge, Error as BudgetError, MemoryVec};
use crate::hierarchy::{Forest, Input, Node, ProcessKey};
use crate::identities::{Identities, Identity, IdentityId, Spec};
use td_std::sync::Arc;

/// The caller supplies exclusive access to the identity pool. A poisoned
/// lock still returns its guard for releasing references during drop.
pub trait IdentityLock {
    type Guard<'a>: core::ops::DerefMut<Target = Identities>
    where
        Self: 'a;
    fn new(pool: Identities) -> Self;
    fn lock(&self) -> Result<Self::Guard<'_>, Self::Guard<'_>>;
}

#[derive(Clone, Copy, Debug)]
pub struct Observed<'a> {
    pub cpu_time_ms: Option<u64>,
    pub input: Input,
    pub name: &'a str,
    pub uid: Option<u32>,
    pub state: u8,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Process {
    pub cpu_time_ms: Option<u64>,
    pub key: ProcessKey,
    pub cpu: Option<u64>,
    pub rss: Option<u64>,
    pub uid: Option<u32>,
    pub state: u8,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Budget(BudgetError),
    Hierarchy(crate::hierarchy::Error),
    Identity(crate::identities::Error),
    Poisoned,
    InvalidTime,
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Budget(error) => error.fmt(f),
            Self::Hierarchy(error) => error.fmt(f),
            Self::Identity(error) => error.fmt(f),
            Self::Poisoned => f.write_str("identity model lock is poisoned"),
            Self::InvalidTime => f.write_str("collection ends before it starts"),
        }
    }
}
impl core::error::Error for Error {}
#[derive(Debug)]
struct Shared<L> {
    budget: Arc<Budget>,
    pool: L,
    _charge: Charge,
}
// Include the Arc header and any padding required by the caller's lock.
#[repr(C)]
struct PoolAllocation<L> {
    counters: [usize; 2],
    shared: Shared<L>,
}
#[derive(Debug)]
pub struct IdentityStore<L>(Arc<Shared<L>>);
impl<L> Clone for IdentityStore<L> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}
impl<L: IdentityLock> IdentityStore<L> {
    pub fn new(budget: &Arc<Budget>) -> Result<Self, Error> {
        // One fixed startup Arc; variable-sized pool storage reserves fallibly.
        let charge = budget
            .charge(core::mem::size_of::<PoolAllocation<L>>())
            .map_err(Error::Budget)?;
        Ok(Self(Arc::new(Shared {
            budget: Arc::clone(budget),
            pool: L::new(Identities::new(budget).map_err(Error::Identity)?),
            _charge: charge,
        })))
    }
    pub fn live_entries(&self) -> Result<usize, Error> {
        Ok(self
            .0
            .pool
            .lock()
            .map_err(|_| Error::Poisoned)?
            .live_entries())
    }
}
pub struct Names<'a> {
    pool: &'a Identities,
    identities: &'a [IdentityId],
}
impl Names<'_> {
    pub fn get(&self, row: usize) -> Option<&Identity> {
        self.identities.get(row).and_then(|id| self.pool.get(*id))
    }
}
#[derive(Debug)]
pub struct Snapshot<L: IdentityLock> {
    pub started_ns: u64,
    pub ended_ns: u64,
    pub partial: bool,
    processes: MemoryVec<Process>,
    forest: Forest,
    identities: MemoryVec<IdentityId>,
    store: IdentityStore<L>,
    _charge: Charge,
}
impl<L: IdentityLock> Snapshot<L> {
    pub fn new(
        store: &IdentityStore<L>,
        rows: &[Observed<'_>],
        started_ns: u64,
        ended_ns: u64,
        partial: bool,
    ) -> Result<Self, Error> {
        let budget = &store.0.budget;
        if rows.len() > crate::hierarchy::ROWS {
            return Err(Error::Hierarchy(crate::hierarchy::Error::InvalidRows));
        }
        if ended_ns < started_ns {
            return Err(Error::InvalidTime);
        }
        let charge = budget
            .charge(core::mem::size_of::<Self>())
            .map_err(Error::Budget)?;
        let mut inputs = MemoryVec::new(budget, rows.len()).map_err(Error::Budget)?;
        let mut processes = MemoryVec::new(budget, rows.len()).map_err(Error::Budget)?;
        let mut specs = MemoryVec::new(budget, rows.len()).map_err(Error::Budget)?;
        for row in rows {
            inputs
                .push(row.input)
                .map_err(|_| Error::Budget(BudgetError::Limit))?;
            processes
                .push(Process {
                    cpu_time_ms: row.cpu_time_ms,
                    key: row.input.key,
                    cpu: row.input.cpu,
                    rss: row.input.rss,
                    uid: row.uid,
                    state: row.state,
                })
                .map_err(|_| Error::Budget(BudgetError::Limit))?;
            specs
                .push(Spec {
                    key: row.input.key,
                    name: row.name,
                })
                .map_err(|_| Error::Budget(BudgetError::Limit))?;
        }
        let forest = Forest::new(budget, &inputs, partial).map_err(Error::Hierarchy)?;
        // No fallible operation follows acquiring the row identity references.
        let identities = store
            .0
            .pool
            .lock()
            .map_err(|_| Error::Poisoned)?
            .intern_batch(&specs)
            .map_err(Error::Identity)?;
        Ok(Self {
            started_ns,
            ended_ns,
            partial,
            processes,
            forest,
            identities,
            store: store.clone(),
            _charge: charge,
        })
    }
    /// Look up the exact process instance and its resolved parent in this sample.
    pub fn detail(&self, key: ProcessKey) -> Option<(&Process, Option<ProcessKey>)> {
        let rows = self.processes();
        let i = rows.binary_search_by_key(&key, |p| p.key).ok()?;
        let parent = self
            .ancestry()
            .get(i)
            .and_then(|node| node.parent)
            .and_then(|p| rows.get(p))
            .map(|p| p.key);
        Some((rows.get(i)?, parent))
    }
    pub fn processes(&self) -> &[Process] {
        &self.processes
    }
    pub fn ancestry(&self) -> &[Node] {
        self.forest.nodes()
    }
    /// The callback holds the identity lock: no I/O, recursive identity access,
    /// snapshot creation or snapshot drops until it returns.
    pub fn with_identities<T>(&self, read: impl FnOnce(Names<'_>) -> T) -> Result<T, Error> {
        let pool = self.store.0.pool.lock().map_err(|_| Error::Poisoned)?;
        Ok(read(Names {
            pool: &pool,
            identities: &self.identities,
        }))
    }
}
impl<L: IdentityLock> Drop for Snapshot<L> {
    fn drop(&mut self) {
        let mut pool = match self.store.0.pool.lock() {
            Ok(pool) | Err(pool) => pool,
        };
        for id in self.identities.iter().copied() {
            // Private snapshot ownership releases each acquired reference once.
            let _ = pool.release(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    #[repr(align(256))]
    struct Aligned(Mutex<Identities>);

    impl IdentityLock for Aligned {
        type Guard<'a> = MutexGuard<'a, Identities>;
        fn new(pool: Identities) -> Self {
            Self(Mutex::new(pool))
        }
        fn lock(&self) -> Result<Self::Guard<'_>, Self::Guard<'_>> {
            self.0.lock().map_err(std::sync::PoisonError::into_inner)
        }
    }

    #[test]
    fn budget_covers_padding_between_arc_header_and_pool() {
        let budget = Budget::new(1 << 20).unwrap();
        let baseline = budget.used();
        let pool = Identities::new(&budget).unwrap();
        let pool_bytes = budget.used() - baseline;
        drop(pool);
        let store = IdentityStore::<Aligned>::new(&budget).unwrap();
        assert_eq!(
            budget.used() - baseline,
            pool_bytes + 256 + core::mem::size_of::<Shared<Aligned>>()
        );
        drop(store);
        assert_eq!(budget.used(), baseline);
    }

    #[test]
    fn poison_blocks_reads_but_drop_still_releases_names() {
        let budget = Budget::new(1 << 20).unwrap();
        let store = IdentityStore::<Aligned>::new(&budget).unwrap();
        let row = Observed {
            input: Input {
                key: ProcessKey {
                    generation: 1,
                    pid: 7,
                    start_ticks: 1,
                },
                parent_pid: None,
                cpu: None,
                rss: None,
            },
            cpu_time_ms: None,
            name: "fixture",
            uid: None,
            state: b'R',
        };
        let snapshot = Snapshot::new(&store, &[row], 1, 2, false).unwrap();
        assert_eq!(store.live_entries(), Ok(1));
        let result = std::panic::catch_unwind(|| snapshot.with_identities(|_| panic!("poison")));
        assert!(result.is_err());
        assert_eq!(snapshot.with_identities(|_| ()), Err(Error::Poisoned));
        drop(snapshot);
        let pool = store.0.pool.0.lock().unwrap_err().into_inner();
        assert_eq!(pool.live_entries(), 0);
    }
}
