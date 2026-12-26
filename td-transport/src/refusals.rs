//! Which refused peers a log is told of: anyone can be refused, as often as
//! they like, so a peer is named once an hour and few are in a minute.
use crate::{listen::PeerKey, ports::Tick};
use std::net::IpAddr;

/// How many peers are remembered to have been named.
const PEERS: usize = 64;
const AN_HOUR: u64 = 3_600_000;
const PER_MINUTE: u32 = 30;
const A_MINUTE: u64 = 60_000;

/// A table of fixed size.
pub struct Refusals {
    named: [Option<(PeerKey, u64)>; PEERS],
    minute: u64,
    count: u32,
    unsaid: u64,
}

impl Default for Refusals {
    fn default() -> Self {
        Self {
            named: [None; PEERS],
            minute: 0,
            count: 0,
            unsaid: 0,
        }
    }
}

impl Refusals {
    /// Whether to name this one; if so, how many since the last were not.
    pub fn admit(&mut self, peer: IpAddr, now: Tick) -> Option<u64> {
        let (peer, now) = (PeerKey::from(peer), now.0);
        if now.saturating_sub(self.minute) >= A_MINUTE {
            (self.minute, self.count) = (now, 0);
        }
        let live = |at: u64| now.saturating_sub(at) < AN_HOUR;
        let mut named = self.named.iter().flatten();
        if self.count >= PER_MINUTE || named.any(|(who, at)| *who == peer && live(*at)) {
            self.unsaid = self.unsaid.saturating_add(1);
            return None;
        }
        // The same peer's place, one never used, or the oldest.
        let place = self.named.iter_mut().min_by_key(|place| match place {
            Some((who, _)) if *who == peer => (0, 0),
            None => (1, 0),
            Some((_, at)) => (2, *at),
        })?;
        *place = Some((peer, now));
        self.count += 1;
        Some(std::mem::take(&mut self.unsaid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(last: u32) -> IpAddr {
        IpAddr::V4(last.into())
    }

    #[test]
    fn a_peer_is_named_once_an_hour() {
        let mut refusals = Refusals::default();
        assert_eq!(refusals.admit(peer(1), Tick(5)), Some(0));
        assert_eq!(refusals.admit(peer(1), Tick(6)), None);
        assert_eq!(refusals.admit(peer(1), Tick(4 + AN_HOUR)), None);
        assert_eq!(refusals.admit(peer(2), Tick(4 + AN_HOUR)), Some(2));
        assert_eq!(refusals.admit(peer(1), Tick(5 + AN_HOUR)), Some(0));
        let six = |last: u16| IpAddr::V6([0x2001, 0xdb8, 0, 1, 0, 0, 0, last].into());
        assert_eq!(refusals.admit(six(1), Tick(6 + AN_HOUR)), Some(0));
        assert_eq!(refusals.admit(six(2), Tick(7 + AN_HOUR)), None);
        let mapped = IpAddr::V6([0, 0, 0, 0, 0, 0xffff, 0, 1].into());
        assert_eq!(refusals.admit(mapped, Tick(8 + AN_HOUR)), None);
    }

    #[test]
    fn a_crowd_is_cut_short_and_counted() {
        let mut refusals = Refusals::default();
        let named = (0..100).filter(|who| refusals.admit(peer(*who), Tick(9)).is_some());
        assert_eq!(named.count(), 30);
        assert_eq!(refusals.admit(peer(200), Tick(9 + A_MINUTE)), Some(70));
        // A full table forgets the oldest first.
        for round in 1..4 {
            for who in 0..30 {
                refusals.admit(
                    peer(1000 * round + who),
                    Tick(10 + u64::from(round) * A_MINUTE),
                );
            }
        }
        let later = Tick(10 + 5 * A_MINUTE);
        assert!(refusals.admit(peer(0), later).is_some());
        assert!(refusals.admit(peer(3000), later).is_none());
    }
}
