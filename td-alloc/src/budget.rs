use crate::raw::Shared;
use crate::{Alloc, Reservations, ScopedReservations};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetError {
    Limit,
    Overflow,
    Allocation,
}
impl From<crate::Error> for BudgetError {
    fn from(_: crate::Error) -> Self {
        Self::Allocation
    }
}
impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Limit => "memory budget exhausted",
            Self::Overflow => "allocation size or ownership count overflow",
            Self::Allocation => "allocator refused storage",
        })
    }
}
impl std::error::Error for BudgetError {}

/// Shared budget identity. Every child and allocation keeps its ancestors alive.
/// Counters charge requested layouts, including budget metadata, not RSS.
pub struct Budget(Shared<State>);
struct State {
    parent: Option<Budget>,
    attempts: Option<Alloc>,
    limited_chain: bool,
    limit: usize,
    used: AtomicUsize,
    depth: usize,
}
impl Drop for State {
    fn drop(&mut self) {
        if let Some(parent) = &self.parent {
            parent.release(Budget::metadata_bytes());
        }
    }
}
impl Budget {
    pub const MAX_DEPTH: usize = 16;
    pub const fn metadata_bytes() -> usize {
        Shared::<State>::bytes()
    }

    /// A byte budget using the calling thread's scoped failure policy.
    pub fn new(limit: usize) -> Result<Self, BudgetError> {
        Self::create(None, limit, 1, None, &ScopedReservations)
    }
    /// The root's own allowance starts after allocating its metadata.
    pub fn with_reservation_limit(limit: usize, attempts: usize) -> Result<Self, BudgetError> {
        Self::create(None, limit, 1, Some(attempts), &Alloc::UNLIMITED)
    }
    pub fn child(&self, limit: usize) -> Result<Self, BudgetError> {
        self.make_child(limit, self.0.get().attempts.as_ref().map(|_| usize::MAX))
    }
    /// Child metadata spends one of the parent's allocation attempts.
    pub fn child_with_reservation_limit(
        &self,
        limit: usize,
        attempts: usize,
    ) -> Result<Self, BudgetError> {
        self.make_child(limit, Some(attempts))
    }
    fn make_child(&self, limit: usize, attempts: Option<usize>) -> Result<Self, BudgetError> {
        let depth = self
            .0
            .get()
            .depth
            .checked_add(1)
            .ok_or(BudgetError::Overflow)?;
        if depth > Self::MAX_DEPTH {
            return Err(BudgetError::Limit);
        }
        Self::create(Some(self.try_clone()?), limit, depth, attempts, self)
    }
    fn create(
        parent: Option<Budget>,
        limit: usize,
        depth: usize,
        attempts: Option<usize>,
        metadata: &impl Reservations,
    ) -> Result<Self, BudgetError> {
        let bytes = Self::metadata_bytes();
        if limit < bytes {
            return Err(BudgetError::Limit);
        }
        let limited_chain = attempts.is_some_and(|n| n != usize::MAX)
            || parent.as_ref().is_some_and(|p| p.0.get().limited_chain);
        if let Some(parent) = &parent {
            parent.acquire(bytes)?;
        }
        // State's destructor returns the parent's metadata charge on failure.
        Ok(Self(Shared::new(
            metadata,
            State {
                parent,
                attempts: attempts.map(Alloc::new),
                limited_chain,
                limit,
                used: AtomicUsize::new(bytes),
                depth,
            },
        )?))
    }
    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        Ok(Self(self.0.try_clone()?))
    }
    /// Whether both handles name the same live budget, without allocating.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0.get(), other.0.get())
    }
    pub fn limit(&self) -> usize {
        self.0.get().limit
    }
    /// Includes conservative admissions in progress on other workers.
    pub fn used(&self) -> usize {
        self.0.get().used.load(Ordering::Relaxed)
    }
    // A sizing hint only: concurrent admission can change any node after its
    // load. Storage must still acquire the complete replacement charge.
    pub(crate) fn remaining(&self) -> usize {
        let state = self.0.get();
        let remaining = state.limit.saturating_sub(self.used());
        match &state.parent {
            Some(parent) => remaining.min(parent.remaining()),
            None => remaining,
        }
    }
    pub fn charge(&self, bytes: usize) -> Result<Charge, BudgetError> {
        let budget = self.try_clone()?;
        if bytes != 0 {
            budget.acquire(bytes)?;
        }
        Ok(Charge { budget, bytes })
    }
    fn acquire(&self, bytes: usize) -> Result<(), BudgetError> {
        let state = self.0.get();
        state
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= state.limit)
            })
            .map_err(|_| BudgetError::Limit)?;
        if let Some(parent) = &state.parent {
            if let Err(error) = parent.acquire(bytes) {
                state.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(error);
            }
        }
        Ok(())
    }
    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.0.get().used.fetch_sub(bytes, Ordering::Relaxed);
        if let Some(parent) = &self.0.get().parent {
            parent.release(bytes);
        }
    }
}

/// Plain vector helpers spend attempts through this implementation. Use a
/// `BudgetVec` to retain a byte charge for the allocated capacity as well.
impl Reservations for Budget {
    fn admit_allocation(&self) -> Result<(), crate::Error> {
        let state = self.0.get();
        let Some(local) = &state.attempts else {
            return ScopedReservations.admit_allocation();
        };
        if !state.limited_chain {
            return Ok(());
        }
        local.admit_with(|| {
            if let Some(parent) = &state.parent {
                if parent.0.get().limited_chain {
                    return parent.admit_allocation();
                }
            }
            Ok(())
        })
    }
}

/// A non-cloneable reservation. Dropping it returns bytes to the entire chain.
/// Reserve before acquiring an external resource and retain until after release.
pub struct Charge {
    budget: Budget,
    bytes: usize,
}
impl Charge {
    // Replace one owned layout while admitting both old and new. Borrow the
    // existing identity instead of cloning it for each reallocation.
    pub(crate) fn replace_layout<T>(
        &mut self,
        bytes: usize,
        replace: impl FnOnce(&Budget) -> Result<T, BudgetError>,
    ) -> Result<T, BudgetError> {
        struct Pending<'a> {
            budget: &'a Budget,
            bytes: usize,
        }
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                self.budget.release(self.bytes);
            }
        }
        self.budget.acquire(bytes)?;
        let mut pending = Pending {
            budget: &self.budget,
            bytes,
        };
        let result = replace(&self.budget)?;
        self.budget.release(self.bytes);
        self.bytes = bytes;
        pending.bytes = 0;
        Ok(result)
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn budget(&self) -> &Budget {
        &self.budget
    }
    /// Return excess reservation to every ancestor without reacquiring the
    /// retained bytes. Release the corresponding resources before calling this;
    /// changing a charge does not resize or free storage.
    ///
    /// A request to grow returns `BudgetError::Limit` and leaves the charge
    /// unchanged. Equal sizes and zero are allowed; this never allocates.
    pub fn shrink_to(&mut self, bytes: usize) -> Result<(), BudgetError> {
        let released = self.bytes.checked_sub(bytes).ok_or(BudgetError::Limit)?;
        self.bytes = bytes;
        if released != 0 {
            self.budget.release(released);
        }
        Ok(())
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    #[test]
    fn identity_distinguishes_shared_handles_from_equal_limits_and_children() {
        let root = Budget::new(4096).unwrap();
        let shared = root.try_clone().unwrap();
        let other = Budget::new(4096).unwrap();
        let child = root.child(4096).unwrap();
        let used = root.used();
        crate::with_reservation_limit(0, || {
            assert!(root.ptr_eq(&shared));
            assert!(shared.ptr_eq(&root));
            assert!(!root.ptr_eq(&other));
            assert!(!root.ptr_eq(&child));
            assert!(child.ptr_eq(&child.try_clone().unwrap()));
        });
        assert_eq!(root.used(), used);
    }

    #[test]
    fn an_ancestor_refusal_returns_the_unused_child_attempt() {
        let root = Budget::with_reservation_limit(8192, 1).unwrap();
        let child = root.child_with_reservation_limit(4096, 1).unwrap();
        assert_eq!(child.admit_allocation(), Err(crate::Error));
        let local = child.0.get().attempts.as_ref().unwrap();
        assert_eq!(local.admit_allocation(), Ok(()));
        assert_eq!(local.admit_allocation(), Err(crate::Error));
    }

    #[test]
    fn replacement_admission_survives_refusal_and_unwind() {
        let root = Budget::new(4096).unwrap();
        let mut charge = root.charge(8).unwrap();
        let refused = charge.replace_layout(16, |_| {
            assert_eq!(root.used(), Budget::metadata_bytes() + 24);
            Err::<(), _>(BudgetError::Allocation)
        });
        assert_eq!(refused, Err(BudgetError::Allocation));
        assert_eq!(charge.bytes(), 8);
        assert_eq!(root.used(), Budget::metadata_bytes() + 8);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = charge.replace_layout::<()>(16, |_| panic!("replacement interrupted"));
        }))
        .is_err());
        assert_eq!(charge.bytes(), 8);
        assert_eq!(root.used(), Budget::metadata_bytes() + 8);
        charge
            .replace_layout(16, |_| {
                assert_eq!(root.used(), Budget::metadata_bytes() + 24);
                Ok(())
            })
            .unwrap();
        assert_eq!(root.used(), Budget::metadata_bytes() + 16);
        drop(charge);
        assert_eq!(root.used(), Budget::metadata_bytes());
    }
}
