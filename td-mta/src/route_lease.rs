//! Route ownership guards. A lease alone cannot authorize SMTP.
use crate::ids::{BootId, RouteClaimId};

pub const LEASE_MS: i64 = 30_000;

/// Historical receipt only; observe/renew must establish current ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Grant {
    pub generation: u64,
    pub claimed_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Busy,
    Clock,
    Stale,
    Capacity,
}

pub(crate) struct Owner {
    pub generation: u64,
    pub boot: Option<BootId>,
    pub operation: Option<RouteClaimId>,
    pub destination: [u8; 32],
    pub last_clock: i64,
    pub expires_at: Option<i64>,
}

impl Owner {
    pub fn valid(&self) -> bool {
        self.generation != 0
            && self.boot.is_some() == self.operation.is_some()
            && self.boot.is_some() == self.expires_at.is_some()
            && self
                .expires_at
                .is_none_or(|expiry| expiry > self.last_clock)
    }
    pub fn successor(old: Option<&Self>, now: i64) -> Result<u64, Refusal> {
        let Some(old) = old else { return Ok(1) };
        if now < old.last_clock {
            return Err(Refusal::Clock);
        }
        if old.expires_at.is_some_and(|expiry| expiry > now) {
            return Err(Refusal::Busy);
        }
        old.generation.checked_add(1).ok_or(Refusal::Capacity)
    }
    pub fn current(
        &self,
        boot: BootId,
        operation: RouteClaimId,
        destination: &[u8; 32],
        generation: u64,
        now: i64,
        unexpired: bool,
    ) -> Result<(), Refusal> {
        if now < self.last_clock {
            return Err(Refusal::Clock);
        }
        if self.generation != generation
            || self.boot != Some(boot)
            || self.operation != Some(operation)
            || self.destination != *destination
            || (unexpired && self.expires_at.is_none_or(|expiry| expiry <= now))
        {
            return Err(Refusal::Stale);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leases_bind_one_generation_and_never_rewind_the_store_clock() {
        let boot = BootId::from_bytes([1; 16]);
        let operation = RouteClaimId::from_bytes([2; 16]);
        let mut owner = Owner {
            generation: 7,
            boot: Some(boot),
            operation: Some(operation),
            destination: [3; 32],
            last_clock: 10,
            expires_at: Some(20),
        };
        assert!(owner.valid());
        assert_eq!(Owner::successor(None, 0), Ok(1));
        assert_eq!(Owner::successor(Some(&owner), 9), Err(Refusal::Clock));
        assert_eq!(Owner::successor(Some(&owner), 19), Err(Refusal::Busy));
        assert_eq!(Owner::successor(Some(&owner), 20), Ok(8));
        let check = |now, unexpired| owner.current(boot, operation, &[3; 32], 7, now, unexpired);
        assert_eq!(check(9, false), Err(Refusal::Clock));
        assert_eq!(check(19, true), Ok(()));
        assert_eq!(check(20, true), Err(Refusal::Stale));
        assert_eq!(check(20, false), Ok(()));
        assert_eq!(
            owner.current(boot, operation, &[4; 32], 7, 19, true),
            Err(Refusal::Stale)
        );
        assert_eq!(
            owner.current(boot, operation, &[3; 32], 8, 19, true),
            Err(Refusal::Stale)
        );
        owner.boot = None;
        assert!(!owner.valid());
        owner.operation = None;
        owner.expires_at = None;
        assert!(owner.valid());
        owner.generation = u64::MAX;
        assert_eq!(Owner::successor(Some(&owner), 10), Err(Refusal::Capacity));
        owner.generation = 0;
        assert!(!owner.valid());
    }
}
