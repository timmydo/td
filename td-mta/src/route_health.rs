//! What the last failure means for a route.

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

#[cfg(test)]
mod tests {
    use super::*;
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
