//! Measure progress between caller-timed samples of a single stage.
use crate::snapshot::Progress;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    Measuring,
    Observed(u64),
    Waiting,
}

/// Observations from bounded status polls, not a guessed download total.
#[derive(Clone, Copy)]
pub struct Transfer {
    progress: Progress,
    began: u64,
    changed: u64,
    rate: Option<u64>,
}

impl Transfer {
    pub fn observe(previous: Option<Self>, progress: Progress, now: u64) -> Self {
        let Some(old) = previous.filter(|old| {
            old.progress.stage == progress.stage
                && old.progress.part == progress.part
                && old.progress.bytes <= progress.bytes
                && old.progress.objects <= progress.objects
        }) else {
            return Self {
                progress,
                began: now,
                changed: now,
                rate: None,
            };
        };
        let elapsed = now.saturating_sub(old.changed);
        let changed =
            old.progress.bytes != progress.bytes || old.progress.objects != progress.objects;
        Self {
            progress,
            began: old.began,
            changed: if changed { now } else { old.changed },
            rate: if changed && elapsed > 0 {
                Some(
                    progress
                        .bytes
                        .saturating_sub(old.progress.bytes)
                        .saturating_mul(1000)
                        / elapsed,
                )
            } else {
                old.rate
            },
        }
    }

    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn elapsed_seconds(&self, now: u64) -> u64 {
        now.saturating_sub(self.began) / 1000
    }

    pub fn rate(&self, now: u64) -> Rate {
        if now.saturating_sub(self.changed) > 5000 {
            Rate::Waiting
        } else {
            self.rate.map_or(Rate::Measuring, Rate::Observed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{Part, Stage};

    #[test]
    fn duplicates_do_not_extend_the_rate_and_a_new_part_resets_it() {
        let mut progress = Progress::idle(Stage::Fetch);
        let first = Transfer::observe(None, progress, 100);
        progress.bytes = 2048;
        let second = Transfer::observe(Some(first), progress, 2100);
        let repeated = Transfer::observe(Some(second), progress, 7000);
        assert_eq!(repeated.rate(7100), Rate::Observed(1024));
        assert_eq!(repeated.rate(7101), Rate::Waiting);
        assert_eq!(repeated.elapsed_seconds(7101), 7);
        progress.part = Some(Part::Runtime);
        let fresh = Transfer::observe(Some(repeated), progress, 8000);
        assert_eq!(fresh.rate(8000), Rate::Measuring);
        assert_eq!(fresh.elapsed_seconds(8000), 0);
    }
}
