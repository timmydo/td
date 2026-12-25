//! How many database connections the frontends may use at once.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Busy,
}

/// Fixed process-local read connection capacity. No waiter queue or retry.
/// Reserve independent capacity for health and settlement outside this pool.
pub struct ReadSlots {
    maximum: usize,
    used: std::sync::atomic::AtomicUsize,
}
impl ReadSlots {
    pub fn new(maximum: usize) -> Result<Self, Error> {
        if !(1..=256).contains(&maximum) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            maximum,
            used: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    pub(crate) fn at_capacity(&self) -> bool {
        self.used.load(std::sync::atomic::Ordering::Acquire) >= self.maximum
    }

    pub(crate) fn acquire(&self) -> Result<ReadPermit<'_>, Error> {
        use std::sync::atomic::Ordering;
        let mut used = self.used.load(Ordering::Relaxed);
        for _ in 0..8 {
            if used >= self.maximum {
                return Err(Error::Busy);
            }
            match self.used.compare_exchange_weak(
                used,
                used + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(ReadPermit(self)),
                Err(current) => used = current,
            }
        }
        Err(Error::Busy)
    }
}
pub(crate) struct ReadPermit<'a>(&'a ReadSlots);
impl Drop for ReadPermit<'_> {
    fn drop(&mut self) {
        self.0
            .used
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn read_capacity_is_fixed_and_released_by_each_owner() {
        assert!(ReadSlots::new(0).is_err());
        assert!(ReadSlots::new(257).is_err());
        let slots = ReadSlots::new(2).unwrap();
        let first = slots.acquire().unwrap();
        let second = slots.acquire().unwrap();
        assert!(matches!(slots.acquire(), Err(Error::Busy)));
        drop(first);
        let replacement = slots.acquire().unwrap();
        assert!(matches!(slots.acquire(), Err(Error::Busy)));
        drop(second);
        drop(replacement);
        assert_eq!(slots.used.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
    #[test]
    fn separate_settlement_capacity_survives_foreground_saturation() {
        let reads = ReadSlots::new(1).unwrap();
        let recovery = ReadSlots::new(1).unwrap();
        let _job = reads.acquire().unwrap();
        assert!(reads.at_capacity());
        assert!(!recovery.at_capacity());
        let held = recovery.acquire().unwrap();
        assert!(recovery.at_capacity());
        drop(held);
        assert!(reads.at_capacity());
        assert!(!recovery.at_capacity());
    }
}
