//! PostgreSQL protocol limits for the shared SMTP validation allowance.
#[cfg(test)]
use crate::limits::MAX_MESSAGE_BYTES;
use crate::{ports::Error, smtp_relay_work::ValidationWork};
#[derive(Clone, Copy)]
pub(crate) struct ValidationBudget {
    work: ValidationWork,
    input: usize,
    output: usize,
    frames: usize,
}
impl ValidationBudget {
    pub(crate) fn for_envelope(recipients: usize) -> Result<Self, Error> {
        Self::new(ValidationWork::for_envelope(recipients)?)
    }
    pub(crate) fn for_source(length: u64) -> Result<Self, Error> {
        Self::new(ValidationWork::for_source(length)?)
    }
    fn new(work: ValidationWork) -> Result<Self, Error> {
        let turns = u64::try_from(work.turns).map_err(|_| Error::Capacity)?;
        let input = turns.checked_mul(1024 * 1024).ok_or(Error::Capacity)?;
        let output = turns.checked_mul(64 * 1024).ok_or(Error::Capacity)?;
        let frames = turns.checked_mul(1088).ok_or(Error::Capacity)?;
        Ok(Self {
            work,
            input: usize::try_from(input).map_err(|_| Error::Capacity)?,
            output: usize::try_from(output).map_err(|_| Error::Capacity)?,
            frames: usize::try_from(frames).map_err(|_| Error::Capacity)?,
        })
    }
    pub(crate) fn turns(self) -> usize {
        self.work.turns
    }
    pub(crate) fn input(self) -> usize {
        self.input
    }
    pub(crate) fn output(self) -> usize {
        self.output
    }
    pub(crate) fn frames(self) -> usize {
        self.frames
    }
    pub(crate) fn io_charge(self) -> u64 {
        self.work.io
    }
    pub(crate) fn record_charge(self) -> u64 {
        self.work.records
    }
    #[cfg(test)]
    pub(super) fn test_turns(turns: u64) -> Result<Self, Error> {
        Self::new(ValidationWork::from_turns(turns)?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn envelope_admission_covers_commands_and_finite_backpressure() {
        assert_eq!(ValidationBudget::for_envelope(1).unwrap().turns(), 14);
        let max = ValidationBudget::for_envelope(100).unwrap();
        assert_eq!(max.turns(), 212);
        assert_eq!(max.input(), 222_298_112);
        assert_eq!(max.output(), 13_893_632);
        assert_eq!(max.frames(), 230_656);
        assert_eq!(max.io_charge(), 250_085_376);
        assert_eq!(max.record_charge(), 868_352);
        for invalid in [0, 101, usize::MAX] {
            assert!(ValidationBudget::for_envelope(invalid).is_err());
        }
    }
    #[test]
    fn source_admission_accounts_for_worst_transparency_and_finite_backpressure() {
        for (length, cells) in [
            (0, 0),
            (2, 1),
            (3, 1),
            (12_288, 1),
            (12_291, 2),
            (64_000, 6),
            (144_000, 12),
            (33_554_432, 2731),
        ] {
            assert_eq!(
                ValidationBudget::for_source(length).unwrap().turns(),
                2 * cells + 1 + 8
            );
        }
        let max = ValidationBudget::for_source(MAX_MESSAGE_BYTES as u64).unwrap();
        assert_eq!(max.turns(), 5471);
        assert_eq!(max.input(), 5_736_759_296);
        assert_eq!(max.output(), 358_547_456);
        assert_eq!(max.frames(), 5_952_448);
        assert_eq!(max.io_charge(), 6_453_854_208);
        assert_eq!(max.record_charge(), 22_409_216);
        assert!(ValidationBudget::for_source(MAX_MESSAGE_BYTES as u64 + 1).is_err());
        assert!(ValidationBudget::for_source(u64::MAX).is_err());
        assert!(ValidationBudget::test_turns(u64::MAX).is_err());
    }
}
