//! Connection slots, independent of listeners.
use core::net::IpAddr;

pub const WORKERS: usize = 8;
pub const PER_PEER: usize = WORKERS / 2;

fn prefix(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(ip) => IpAddr::V6((u128::from(ip) & (u128::MAX << 64)).into()),
        v4 => v4,
    }
}

#[derive(Default)]
pub struct Slots([Option<IpAddr>; WORKERS]);
impl Slots {
    pub fn admit(&mut self, address: IpAddr, per_peer: usize) -> Option<usize> {
        let peer = prefix(address);
        let entries = &mut self.0;
        if entries.iter().flatten().filter(|ip| **ip == peer).count() >= per_peer {
            return None;
        }
        let (index, entry) = entries
            .iter_mut()
            .enumerate()
            .find(|(_, entry)| entry.is_none())?;
        *entry = Some(peer);

        Some(index)
    }
    pub fn release(&mut self, index: usize) {
        if let Some(slot) = self.0.get_mut(index) {
            *slot = None;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn peer_prefixes_share_capacity() {
        let mut slots = Slots::default();
        let lease = slots.admit("2001:db8::1".parse().unwrap(), 1).unwrap();
        assert_eq!(slots.admit("2001:db8::2".parse().unwrap(), 1), None);
        slots.release(lease);
        assert_eq!(slots.admit("2001:db8::2".parse().unwrap(), 1), Some(lease));
    }
}
