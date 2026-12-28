//! Admission of one DATA job before 354: a global limit with per-peer shares,
//! the work it may use and its recipients, whatever store publishes it.
use crate::{
    admission::{
        work::{Charge, Meter, Stop},
        WorkLimits,
    },
    clock::RuntimeClock,
    ids::AccountId,
    ports::{Clock, Error, Tick},
    smtp_rate::PeerKey,
    smtp_session::{Envelope, Settings},
    smtp_storage::{Begin, Failure},
};
use std::{
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, TryLockError,
    },
};

/// How far a sender of DATA may fall behind the minimum rate, and how long
/// one that sends nothing is therefore safe.
const PACE_MS: u64 = 10_000;
/// How long one that waits for a place does so. It is longer than the slowest
/// sender is safe.
pub(crate) const PLACE_SECONDS: u64 = 15;

/// Whether a sender of DATA keeps to a minimum rate. What it sent faster
/// does not count for longer than [`PACE_MS`].
pub(crate) struct Pace {
    until: u64,
    /// Bytes a second.
    rate: u64,
}
impl Pace {
    pub(crate) fn new(now: Tick, rate: u64) -> Self {
        Self {
            until: Self::latest(now),
            rate: rate.max(1),
        }
    }
    fn latest(now: Tick) -> u64 {
        now.0.saturating_add(PACE_MS).saturating_mul(1000)
    }
    pub(crate) fn received(&mut self, bytes: usize, now: Tick) {
        let time = (bytes as u64).saturating_mul(1_000_000) / self.rate;
        self.until = self.until.saturating_add(time).min(Self::latest(now));
    }
    /// Until when it keeps up if it sends nothing more, in microseconds.
    pub(crate) fn until(&self) -> u64 {
        self.until
    }
    /// For how many microseconds it has been too slow, if it is.
    pub(crate) fn behind(&self, now: Tick) -> Option<u64> {
        now.0.saturating_mul(1000).checked_sub(self.until)
    }
}

pub(crate) struct Admissions {
    occupied: [AtomicBool; crate::limits::SMTP_DATA_JOBS],
    peers: Mutex<[Option<PeerKey>; crate::limits::SMTP_DATA_JOBS]>,
}
impl Admissions {
    pub(crate) fn new() -> Self {
        Self {
            occupied: [const { AtomicBool::new(false) }; crate::limits::SMTP_DATA_JOBS],
            peers: Mutex::new([None; crate::limits::SMTP_DATA_JOBS]),
        }
    }
    pub(crate) fn acquire(&self, peer: IpAddr) -> Result<Permit<'_>, Failure> {
        let key = PeerKey::from(peer);
        let mut peers = self.peers.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => Failure::Retry,
            TryLockError::Poisoned(_) => Failure::Refused(Error::Invalid),
        })?;
        if self
            .occupied
            .iter()
            .zip(peers.iter())
            .filter(|(busy, label)| busy.load(Ordering::Acquire) && **label == Some(key))
            .count()
            >= crate::limits::SMTP_DATA_PER_PEER
        {
            return Err(Failure::Retry);
        }
        for (occupied, label) in self.occupied.iter().zip(peers.iter_mut()) {
            if occupied
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                *label = Some(key);
                return Ok(Permit(occupied));
            }
        }
        Err(Failure::Full)
    }
}
pub(crate) struct Permit<'a>(&'a AtomicBool);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// What one backend admits, from its selected configuration.
pub(crate) struct Window<'a> {
    pub generation: u64,
    pub clock: &'a Arc<RuntimeClock>,
    pub capacity: u64,
    pub header: usize,
    pub recipients: usize,
    pub work: WorkLimits,
}
/// One started job: its place, the borrowed envelope and the charged work.
pub(crate) struct Accepted<'p, 's, 'cfg> {
    pub permit: Permit<'p>,
    pub settings: &'s Settings<'cfg>,
    pub envelope: &'s Envelope,
    pub extended: bool,
    pub maximum: usize,
    pub meter: Meter,
}
impl Window<'_> {
    /// Refuse a transaction this backend cannot hold, then take a place and
    /// charge the buffers DATA fills.
    pub(crate) fn start<'p, 's, 'cfg>(
        &self,
        slots: &'p Admissions,
        input: &Begin<'s, 'cfg>,
        bound: impl Fn(AccountId) -> bool,
    ) -> Result<Accepted<'p, 's, 'cfg>, Failure> {
        let shared = Arc::clone(self.clock);
        let shared: Arc<dyn Clock> = shared;
        if !Arc::ptr_eq(&shared, &input.clock) || input.config_generation != self.generation {
            return Err(Failure::Refused(Error::Forbidden));
        }
        let (settings, envelope, extended) =
            input.session.delivery_context().map_err(Failure::Refused)?;
        let allowance = crate::receiving_headers::trace_allowance(settings.hostname)
            .map_err(Failure::Refused)?;
        if envelope.recipients.is_empty()
            || envelope
                .recipients
                .iter()
                .any(|recipient| !bound(recipient.account))
            || settings.message_bytes as u64 > self.capacity
            || settings.trace_bytes < allowance
            || input.header_bytes == 0
            || input.header_bytes > self.header
            || input.header_bytes > settings.message_bytes
            || envelope.recipients.len() > self.recipients
        {
            return Err(Failure::Refused(Error::Invalid));
        }

        let permit = slots.acquire(input.peer)?;
        let limits = self.work;
        let maximum = input.session.incoming_limit();
        let mut meter = Meter::new(
            input.deadline,
            Charge {
                io_bytes: limits.foreground_io_bytes,
                records: limits.foreground_records,
                output_bytes: self.capacity * 2
                    + 1024 * 1024
                    + crate::limits::SMTP_FANOUT_METADATA_BYTES as u64,
                ..Charge::default()
            },
        );
        // Admit the resident DATA buffer and bounded receipt copies before 354.
        charge(
            self.clock,
            &mut meter,
            Charge {
                io_bytes: 4 * crate::format::MAX_VALUE_BYTES as u64,
                output_bytes: maximum as u64 + 2 * crate::format::MAX_VALUE_BYTES as u64,
                records: 1,
                ..Charge::default()
            },
        )?;
        Ok(Accepted {
            permit,
            settings,
            envelope,
            extended,
            maximum,
            meter,
        })
    }
}

pub(crate) fn charge(
    clock: &RuntimeClock,
    meter: &mut Meter,
    amount: Charge,
) -> Result<(), Failure> {
    meter
        .charge(clock.monotonic().map_err(Failure::Refused)?, amount)
        .map_err(|error| {
            Failure::Refused(if error == Stop::Deadline {
                Error::Deadline
            } else {
                Error::Capacity
            })
        })
}

/// Encode every recipient in RCPT order and return the length.
pub(crate) fn encode_envelope<'a>(
    envelope: &'a Envelope,
    addresses: &mut [&'a str],
    bytes: &mut [u8],
) -> Result<usize, Failure> {
    let all = addresses
        .get_mut(..envelope.recipients.len())
        .ok_or(Failure::Refused(Error::Capacity))?;
    for (dest, recipient) in all.iter_mut().zip(&envelope.recipients) {
        *dest = &recipient.address;
    }
    crate::format::row::ReceiptRecipients::encode(all, bytes)
        .map(|encoded| encoded.encoded().len())
        .map_err(|_| Failure::Refused(Error::Invalid))
}

/// Visit accounts in first-RCPT order and retain every spelling and repeat.
pub(crate) fn groups<'a>(
    envelope: &'a Envelope,
    addresses: &mut [&'a str],
    mut visit: impl FnMut(AccountId, &[&'a str]) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let capacity = Failure::Refused(Error::Capacity);
    let mut seen = [None; crate::config::identities::MAX_ACCOUNTS];
    let mut used = 0;
    for target in &envelope.recipients {
        if seen.contains(&Some(target.account)) {
            continue;
        }
        *seen.get_mut(used).ok_or(capacity)? = Some(target.account);
        used += 1;
    }
    if used == 0 {
        return Err(Failure::Refused(Error::Invalid));
    }
    if addresses.len() < envelope.recipients.len() {
        return Err(capacity);
    }
    for account in seen.into_iter().flatten() {
        let mut count = 0;
        for item in envelope.recipients.iter().filter(|p| p.account == account) {
            *addresses.get_mut(count).ok_or(capacity)? = &item.address;
            count += 1;
        }
        visit(account, addresses.get(..count).ok_or(capacity)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn peer_capacity_preserves_other_peers_and_releases_without_lock() {
        let slots = Admissions::new();
        let v4 = Ipv4Addr::new(192, 0, 2, 1);
        let first = IpAddr::V4(v4);
        let mapped = IpAddr::V6(v4.to_ipv6_mapped());
        let second = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, 1));
        let sibling = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, 2));
        let a = slots.acquire(first).unwrap();
        let b = slots.acquire(mapped).unwrap();
        assert!(matches!(slots.acquire(first), Err(Failure::Retry)));
        let c = slots.acquire(second).unwrap();
        let d = slots.acquire(sibling).unwrap();
        assert!(matches!(
            slots.acquire(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            Err(Failure::Full)
        ));
        let lock = slots.peers.lock().unwrap();
        std::thread::scope(|scope| scope.spawn(|| drop(a)).join().unwrap());
        assert!(matches!(slots.acquire(first), Err(Failure::Retry)));
        drop(lock);
        assert!(matches!(slots.acquire(second), Err(Failure::Retry)));
        let replacement = slots.acquire(first).unwrap();
        assert!(matches!(slots.acquire(first), Err(Failure::Retry)));
        drop((b, c, d, replacement));
        let fresh = slots.acquire(second).unwrap();
        let fresh2 = slots.acquire(second).unwrap();
        assert!(matches!(slots.acquire(second), Err(Failure::Retry)));
        drop((fresh, fresh2));
    }

    #[test]
    fn a_sender_keeps_its_place_as_long_as_it_keeps_the_minimum_rate() {
        const SECOND: u64 = 1000;
        let behind = |pace: &Pace, second| pace.behind(Tick(second * SECOND)).is_some();
        // One that sends nothing.
        let pace = Pace::new(Tick(0), 1000);
        assert!(!behind(&pace, 9) && behind(&pace, 10));
        // One that sends as fast as it must, and one half as fast.
        let (mut enough, mut half) = (Pace::new(Tick(0), 1000), Pace::new(Tick(0), 1000));
        for tenth in 1..=6000 {
            let now = Tick(tenth * SECOND / 10);
            enough.received(100, now);
            half.received(50, now);
            assert_eq!(enough.behind(now), None);
            assert_eq!(half.behind(now).is_some(), tenth >= 200, "{tenth}");
        }
        // One that sent much at first is not safe for longer.
        let mut early = Pace::new(Tick(0), 1000);
        early.received(1_000_000, Tick(SECOND));
        assert!(!behind(&early, 10) && behind(&early, 11));
        // The longer one is behind, the slower it is.
        let mut other = Pace::new(Tick(0), 1000);
        other.received(500, Tick(SECOND));
        let late = Tick(60 * SECOND);
        assert!(pace.behind(late) > other.behind(late));
        const { assert!(PLACE_SECONDS * SECOND > PACE_MS) };
    }

    #[test]
    fn private_rcpt_groups_preserve_duplicate_aliases_and_refuse_short_scratch() {
        use crate::smtp_session::Recipient;
        let a = AccountId::from_bytes([2; 16]);
        let b = AccountId::from_bytes([1; 16]);
        let item = |account, address: &str| Recipient {
            account,
            address: address.into(),
        };
        let mut envelope = Envelope {
            ehlo: "smtp.test".into(),
            reverse_path: String::new(),
            eight_bit: false,
            declared_bytes: None,
            recipients: vec![
                item(a, "a@test"),
                item(b, "b@test"),
                item(a, "c@test"),
                item(a, "a@test"),
            ],
        };
        let mut addresses = [""; 5];
        let mut bytes = [0; 128];
        let n = encode_envelope(&envelope, &mut addresses, &mut bytes).unwrap();
        let all = crate::format::row::ReceiptRecipients::decode(bytes.get(..n).unwrap()).unwrap();
        assert!(all
            .iter()
            .unwrap()
            .eq(["a@test", "b@test", "c@test", "a@test"].map(Ok)));
        let mut expect = [
            (a, &["a@test", "c@test", "a@test"][..]),
            (b, &["b@test"][..]),
        ]
        .into_iter();
        groups(&envelope, &mut addresses, |id, names| {
            assert_eq!(expect.next(), Some((id, names)));
            Ok(())
        })
        .unwrap();
        assert!(expect.next().is_none());
        let mut calls = 0;
        let mut count = |_: AccountId, _: &[&str]| {
            calls += 1;
            Ok(())
        };
        assert_eq!(
            groups(&envelope, &mut [""; 3], &mut count),
            Err(Failure::Refused(Error::Capacity))
        );
        envelope.recipients = (0..=crate::config::identities::MAX_ACCOUNTS)
            .map(|n| item(AccountId::from_bytes([n as u8; 16]), "user@test"))
            .collect();
        assert_eq!(
            groups(
                &envelope,
                &mut [""; crate::config::identities::MAX_ACCOUNTS + 1],
                &mut count
            ),
            Err(Failure::Refused(Error::Capacity))
        );
        assert_eq!(calls, 0);
    }
}
