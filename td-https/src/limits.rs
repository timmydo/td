//! Bound simultaneous connections before any TLS work.
use std::{net::IpAddr, sync::Mutex};

pub(super) use crate::admission::WORKERS;
use crate::admission::{Slots, PER_PEER};

#[derive(Default)]
pub(super) struct Limits(Mutex<Slots>);
pub(super) struct Permit<'a> {
    limits: &'a Limits,
    index: usize,
}

impl Limits {
    pub(super) fn admit(&self, address: IpAddr) -> Option<Permit<'_>> {
        self.limited(address, PER_PEER)
    }
    pub(super) fn limited(&self, address: IpAddr, per_peer: usize) -> Option<Permit<'_>> {
        let index = self.0.lock().ok()?.admit(address, per_peer)?;
        Some(Permit {
            limits: self,
            index,
        })
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.limits.0.lock() {
            entries.release(self.index);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn independent_buckets_and_reuse() {
        let limits = Limits::default();
        let a = "127.0.0.1".parse().unwrap();
        let b = "2001:db8::1".parse().unwrap();
        let c = "2001:db8:0:1::1".parse().unwrap();
        let mut leases = Vec::new();
        for _ in 0..PER_PEER {
            leases.push(limits.admit(a).unwrap());
        }
        assert!(limits.admit("::ffff:127.0.0.1".parse().unwrap()).is_none());
        assert!(limits.admit(c).is_some());
        for _ in 0..PER_PEER {
            leases.push(limits.admit(b).unwrap());
        }
        assert!(limits.admit(c).is_none());
        leases.remove(0);
        assert!(limits.admit("2001:db8::2".parse().unwrap()).is_none());
        assert!(limits.admit(c).is_some());
        assert!(limits.admit(a).is_some());
        drop(leases);
        assert!(limits.admit(b).is_some());
    }
}
