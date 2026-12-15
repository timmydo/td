//! The collection worker and window share one synchronized identity pool.
use crate::identities::Identities;
pub use snapshot::{Error, Names, Observed, Process};
use std::sync::{Mutex, MutexGuard};
use td_taskmgr_model::snapshot;

pub type IdentityStore = snapshot::IdentityStore<Pool>;
pub type Snapshot = snapshot::Snapshot<Pool>;

#[derive(Debug)]
pub struct Pool(Mutex<Identities>);

impl snapshot::IdentityLock for Pool {
    type Guard<'a> = MutexGuard<'a, Identities>;

    fn new(pool: Identities) -> Self {
        Self(Mutex::new(pool))
    }

    fn lock(&self) -> Result<Self::Guard<'_>, Self::Guard<'_>> {
        self.0.lock().map_err(std::sync::PoisonError::into_inner)
    }
}
