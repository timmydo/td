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

/// Bytes in decimal units, as a download is sized.
pub fn size(bytes: u64) -> impl core::fmt::Display {
    core::fmt::from_fn(move |f| {
        if bytes < 1000 {
            return write!(f, "{bytes} bytes");
        }
        let mut value = bytes as f64 / 1000.0;
        for unit in ["kB", "MB", "GB"] {
            if value < 1000.0 {
                return write!(f, "{value:.1} {unit}");
            }
            value /= 1000.0;
        }
        write!(f, "{value:.1} TB")
    })
}

/// A count with its thousands apart.
pub fn count(value: u64) -> impl core::fmt::Display {
    fn grouped(f: &mut core::fmt::Formatter<'_>, value: u64) -> core::fmt::Result {
        if value < 1000 {
            return write!(f, "{value}");
        }
        grouped(f, value / 1000)?;
        write!(f, ",{:03}", value % 1000)
    }
    core::fmt::from_fn(move |f| grouped(f, value))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Detail {
    Normal,
    Note,
}

impl Transfer {
    /// Emit only observed progress. Object counts can grow while fetching.
    pub fn details<E>(
        &self,
        now: u64,
        mut line: impl FnMut(core::fmt::Arguments<'_>, Detail) -> Result<(), E>,
    ) -> Result<(), E> {
        use crate::snapshot::{Part, Stage};
        use Detail::{Normal, Note};
        let progress = self.progress();
        let doing = match progress.stage {
            Stage::Busy => "Starting",
            Stage::Resolve => "Asking Flathub what to fetch",
            Stage::Fetch => "Fetching",
            Stage::Materialize => "Writing the files",
            Stage::Validate => "Checking the files",
            Stage::Publish => "Publishing",
            Stage::Collect => "Collecting old versions",
            Stage::Revalidate => "Checking the files it has again",
            Stage::Remove => "Removing",
            Stage::DeleteData => "Deleting its data",
        };
        let part = match progress.part {
            Some(Part::Application) => " the application",
            Some(Part::Runtime) => " the runtime",
            None => "",
        };

        line(format_args!("Working: {doing}{part}."), Normal)?;
        if progress.objects_known > 0 || progress.bytes > 0 {
            line(
                format_args!(
                    "{} downloaded; {} of {} objects found so far completed.",
                    size(progress.bytes),
                    count(progress.objects),
                    count(progress.objects_known)
                ),
                Normal,
            )?;
        }
        let elapsed = self.elapsed_seconds(now);
        if progress.stage == Stage::Fetch {
            line(
                format_args!("Total download size is unknown; more objects may be discovered."),
                Note,
            )?;
            let rate = core::fmt::from_fn(|f| match self.rate(now) {
                Rate::Waiting => f.write_str("waiting for download progress"),
                Rate::Observed(rate) => write!(f, "{}/s observed", size(rate)),
                Rate::Measuring => f.write_str("measuring download speed"),
            });

            line(format_args!("{rate}; {elapsed}s in this stage."), Normal)
        } else {
            line(format_args!("{elapsed}s in this stage."), Note)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{Part, Stage};

    #[test]
    fn progress_lines_follow_the_samples_and_stop_at_a_refusal() {
        let mut progress = Progress::idle(Stage::Fetch);
        progress.part = Some(Part::Runtime);
        progress.objects_known = 12345;
        let transfer = Transfer::observe(None, progress, 0);
        let mut lines = Vec::new();
        assert_eq!(
            transfer.details(6000, |text, tone| {
                lines.push((text.to_string(), tone));
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().map(|(text, _)| text.as_str()).eq([
            "Working: Fetching the runtime.",
            "0 bytes downloaded; 0 of 12,345 objects found so far completed.",
            "Total download size is unknown; more objects may be discovered.",
            "waiting for download progress; 6s in this stage."
        ]));
        let mut visits = 0;
        assert_eq!(
            transfer.details(0, |_, _| {
                visits += 1;
                Err(())
            }),
            Err(())
        );
        assert_eq!(visits, 1);
    }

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
