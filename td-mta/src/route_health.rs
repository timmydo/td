//! What the last failure means for a route, and the receipts that change it.
use crate::ids::{AccountId, AttemptId, BootId, RouteClaimId, RouteRepairId, StoreEpoch};
use td_crypto::{Crypto, Digest, Provider};

/// Another route's retired settlement is kept this long after preparation.
pub const RECEIPT_RETENTION_MS: i64 = 3_600_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct State {
    pub revision: u64,
    pub failure_count: u32,
    pub reason: i64,
    pub failed_at: Option<i64>,
    pub next_at: Option<i64>,
    pub repair_generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Block {
    Clock,
    RepairRequired,
    Backoff,
}
impl State {
    pub(crate) fn valid(&self) -> bool {
        let Self {
            revision,
            failure_count: count,
            reason,
            failed_at: failed,
            next_at: next,
            repair_generation: repair,
        } = *self;
        let (Some(failed), Some(next)) = (failed, next) else {
            return revision > 0
                && count == 0
                && reason == 0
                && failed.is_none()
                && next.is_none()
                && repair.is_none();
        };
        revision > 0
            && count > 0
            && matches!(reason, 0 | 3 | 4 | 5 | 8)
            && repair.is_none_or(|g| g != 0 && matches!(reason, 4 | 5))
            && failed >= 0
            && next.checked_sub(failed).is_some_and(|delay| {
                (crate::queue_clock::RetryFloor::LOWEST_MS..=3_600_000).contains(&delay)
            })
    }
    /// Whether a route that waits for an operator may be tried all the same.
    /// The smart host may have mended its certificate, and gets no password
    /// before it did. A refused password is not said twice.
    pub(crate) fn probe(&self, timestamp: i64, pause: std::time::Duration) -> bool {
        let pause = i64::try_from(pause.as_millis()).unwrap_or(i64::MAX);
        self.repair_generation.is_some()
            && self.reason == Failure::Tls.code()
            && self
                .failed_at
                .is_some_and(|failed| timestamp >= failed.saturating_add(pause))
    }
    pub(crate) fn admit(&self, timestamp: i64) -> Result<(), Block> {
        if self.failed_at.is_some_and(|failed| timestamp < failed) {
            return Err(Block::Clock);
        }
        if self.repair_generation.is_some() {
            return Err(Block::RepairRequired);
        }
        if self.next_at.is_some_and(|next| timestamp < next) {
            return Err(Block::Backoff);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    Network,
    Tls,
    Auth,
    Protocol,
}
impl Failure {
    pub(crate) fn code(self) -> i64 {
        match self {
            Self::Network => 3,
            Self::Tls => 4,
            Self::Auth => 5,
            Self::Protocol => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Failure(AttemptId, Failure),
    Repair(RouteRepairId, u64),
    Success(AttemptId),
}
pub(crate) struct Key<'a> {
    pub epoch: StoreEpoch,
    pub account: AccountId,
    pub route: &'a str,
    pub destination: &'a [u8; 32],
    pub operation: RouteClaimId,
    pub boot: BootId,
    pub generation: u64,
}
impl Key<'_> {
    pub fn digest(&self, action: Action) -> Option<[u8; 32]> {
        let mut hash = Provider.sha256().ok()?;
        let mut field = |value: &[u8]| {
            hash.update(&(value.len() as u64).to_be_bytes()).ok()?;
            hash.update(value).ok()
        };
        field(match action {
            Action::Failure(..) => b"td-mta route failure v1",
            Action::Repair(..) => b"td-mta route repair v1",
            Action::Success(..) => b"td-mta route success v1",
        })?;
        for bytes in [
            self.epoch.as_bytes().as_slice(),
            self.account.as_bytes(),
            self.route.as_bytes(),
            self.destination,
            self.operation.as_bytes(),
            self.boot.as_bytes(),
            &self.generation.to_be_bytes(),
        ] {
            field(bytes)?;
        }
        match action {
            Action::Failure(attempt, failure) => {
                field(attempt.as_bytes())?;
                field(&failure.code().to_be_bytes())?;
            }
            Action::Repair(id, generation) => {
                field(&generation.to_be_bytes())?;
                field(id.as_bytes())?;
            }
            Action::Success(attempt) => field(attempt.as_bytes())?,
        }
        hash.finish().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn health_receipt_actions_preserve_v1() {
        let key = Key {
            epoch: StoreEpoch::from_bytes([1; 16]),
            account: AccountId::from_bytes([2; 16]),
            route: "relay",
            destination: &[3; 32],
            operation: RouteClaimId::from_bytes([4; 16]),
            boot: BootId::from_bytes([5; 16]),
            generation: 6,
        };
        let attempt = AttemptId::from_bytes([7; 16]);
        let repair = RouteRepairId::from_bytes([8; 16]);
        for (action, expected) in [
            (
                Action::Failure(attempt, Failure::Protocol),
                [
                    147, 162, 186, 205, 55, 101, 64, 252, 57, 145, 57, 129, 118, 12, 17, 3, 5, 100,
                    134, 75, 185, 204, 55, 20, 71, 42, 32, 121, 34, 170, 250, 174,
                ],
            ),
            (
                Action::Repair(repair, 9),
                [
                    158, 40, 246, 108, 197, 69, 123, 67, 132, 153, 228, 199, 174, 225, 248, 132,
                    46, 0, 95, 58, 38, 82, 244, 44, 202, 183, 185, 26, 196, 188, 162, 6,
                ],
            ),
            (
                Action::Success(attempt),
                [
                    120, 109, 46, 235, 30, 114, 243, 166, 254, 120, 73, 9, 63, 59, 79, 11, 40, 23,
                    14, 224, 115, 164, 131, 47, 148, 240, 106, 111, 61, 118, 16, 171,
                ],
            ),
        ] {
            assert_eq!(key.digest(action), Some(expected))
        }
    }
    #[test]
    fn route_health_decodes_backoff_and_explicit_repair_without_clock_reversal() {
        let clear = State {
            revision: 1,
            failure_count: 0,
            reason: 0,
            failed_at: None,
            next_at: None,
            repair_generation: None,
        };
        assert!(clear.valid());
        assert!(!State {
            revision: 0,
            ..clear
        }
        .valid());
        assert!(!State {
            next_at: Some(1000),
            ..clear
        }
        .valid());
        let failed = State {
            failure_count: 1,
            failed_at: Some(1),
            next_at: Some(1001),
            reason: 3,
            ..clear
        };
        assert!(failed.valid());
        assert_eq!(failed.admit(0), Err(Block::Clock));
        assert_eq!(failed.admit(1000), Err(Block::Backoff));
        assert_eq!(failed.admit(1001), Ok(()));
        assert!(!State {
            next_at: Some(1000),
            ..failed
        }
        .valid());
        assert!(State {
            next_at: Some(3600001),
            ..failed
        }
        .valid());
        assert!(!State {
            next_at: Some(3600002),
            ..failed
        }
        .valid());
        assert!(!State {
            repair_generation: Some(7),
            ..failed
        }
        .valid());
        for reason in [4, 5] {
            let repair = State {
                reason,
                repair_generation: Some(7),
                ..failed
            };
            assert!(repair.valid());
            assert!(!State {
                repair_generation: Some(0),
                ..repair
            }
            .valid());
            assert_eq!(repair.admit(0), Err(Block::Clock));
            assert_eq!(repair.admit(10), Err(Block::RepairRequired));
            assert_eq!(repair.admit(1002), Err(Block::RepairRequired));
        }
    }
}
