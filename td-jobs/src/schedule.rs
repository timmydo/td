//! The regular turn belongs to its start. Only retries count from the end.

use crate::config::Every;
use std::fmt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

const FIRST_RETRY: i64 = 15 * 60;
const LATER_RETRY: i64 = 6 * 3600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    Never,
    Running,
    Exit(i32),
    Signal(i32),
    Error,
}

impl Outcome {
    pub fn ended(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Exit(code),
            (None, Some(signal)) => Self::Signal(signal),
            _ => Self::Error,
        }
    }

    fn failed(self) -> bool {
        !matches!(self, Self::Never | Self::Running | Self::Exit(0))
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Never => f.write_str("never run"),
            Self::Running => f.write_str("running"),
            Self::Exit(0) => f.write_str("succeeded"),
            Self::Exit(code) => write!(f, "failed (exit {code})"),
            Self::Signal(signal) => write!(f, "failed (signal {signal})"),
            Self::Error => f.write_str("failed (see log)"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub outcome: Outcome,
    pub started: i64,
    regular: i64,
    ended: i64,
    pub invalid: bool,
    pub notified: bool,
}

impl Record {
    pub fn failed(&self) -> bool {
        self.invalid || self.outcome.failed()
    }

    // Move scheduling anchors back only when overtaken by a clock correction.
    // Keep the actual start visible even if it is in the future.
    pub fn correct_clock(&mut self, now: i64) {
        self.regular = self.regular.min(now);
        self.ended = self.ended.min(now);
    }

    pub fn regular_due(&self, every: Every) -> i64 {
        self.regular.saturating_add(every.seconds())
    }

    pub fn due(&self, every: Every) -> i64 {
        if self.invalid || matches!(self.outcome, Outcome::Never | Outcome::Running) {
            return i64::MIN;
        }
        let regular = self.regular_due(every);
        if self.failed() {
            // A retry started after the regular anchor. A future start
            // reflects a clock correction, so give it the short delay.
            let delay = if self.started > self.regular && self.started <= self.ended {
                LATER_RETRY
            } else {
                FIRST_RETRY
            };
            regular.min(self.ended.saturating_add(delay))
        } else {
            regular
        }
    }

    pub fn begin(&mut self, now: i64, every: Every, manual: bool) {
        let retry = self.outcome.failed() && !self.invalid && now < self.regular_due(every);
        if manual || !retry {
            self.regular = now;
        }
        self.invalid = false;
        self.started = now;
        self.outcome = Outcome::Running;
    }

    pub fn finish(&mut self, now: i64, outcome: Outcome) {
        self.ended = now;
        self.outcome = outcome;
        self.correct_clock(now);
    }

    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix("v1 ")?.strip_suffix('\n')?.split(' ');
        let started = fields.next()?.parse().ok()?;
        let regular = fields.next()?.parse().ok()?;
        let ended = fields.next()?.parse().ok()?;
        let invalid = fields.next()?.parse().ok()?;
        let notified = fields.next()?.parse().ok()?;
        let outcome = match fields.next()? {
            "never" => Outcome::Never,
            "running" => Outcome::Running,
            "exit" => Outcome::Exit(fields.next()?.parse::<u8>().ok()?.into()),
            "signal" => Outcome::Signal(fields.next()?.parse::<u8>().ok()?.into()),
            "error" => Outcome::Error,
            _ => return None,
        };
        fields.next().is_none().then_some(Self {
            outcome,
            started,
            regular,
            ended,
            invalid,
            notified,
        })
    }
}

impl fmt::Display for Record {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "v1 {} {} {} {} {} ",
            self.started, self.regular, self.ended, self.invalid, self.notified
        )?;
        match self.outcome {
            Outcome::Never => writeln!(out, "never"),
            Outcome::Running => writeln!(out, "running"),
            Outcome::Exit(code) => writeln!(out, "exit {code}"),
            Outcome::Signal(signal) => writeln!(out, "signal {signal}"),
            Outcome::Error => writeln!(out, "error"),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use Every::*;

    #[test]
    fn coalesce_missed_turns_and_wait_for_the_regular_anchor_after_a_retry() {
        for (period, seconds) in [(Hour, 3600), (Day, 86_400), (Week, 604_800)] {
            let mut r = Record::default();
            assert!(r.due(period) <= 0);
            r.begin(10, period, false);
            r.finish(70, Outcome::Exit(1));
            assert_eq!(r.due(period), 970);
            r.begin(970, period, false);
            r.finish(980, Outcome::Exit(0));
            assert_eq!(r.due(period), 10 + seconds);
            let late = 11 * seconds;
            r.begin(late, period, false);
            r.finish(late + 5, Outcome::Exit(0));
            assert_eq!(r.due(period), late + seconds);
            r.begin(late + 60, period, true);
            r.finish(late + seconds, Outcome::Error);
            assert_eq!(r.due(period), late + seconds + 60);
        }
    }

    #[test]
    fn back_off_after_the_first_retry_without_deferring_a_regular_turn() {
        for period in [Hour, Day, Week] {
            let mut r = Record::default();
            r.begin(100, period, false);
            r.finish(105, Outcome::Exit(1));
            assert_eq!(r.due(period), 1005);
            r.begin(1005, period, false);
            r.finish(1010, Outcome::Exit(1));
            let regular = 100 + period.seconds();
            let restored = Record::parse(&r.to_string()).unwrap();
            assert_eq!(restored.due(period), regular.min(1010 + 6 * 3600));
            r.begin(regular, period, false);
            r.finish(regular + 20, Outcome::Error);
            assert_eq!(r.due(period), regular + 20 + 900);
        }
    }

    #[test]
    fn a_long_run_can_be_due_and_a_lost_run_or_repaired_file_always_is() {
        let mut r = Record::default();
        r.begin(100, Hour, false);
        let recovered = Record::parse(&r.to_string()).unwrap();
        assert!(recovered.due(Hour) <= 101);
        r.finish(7200, Outcome::Exit(0));
        assert!(r.due(Hour) <= 7200);
        r.begin(7200, Hour, false);
        r.finish(7300, Outcome::Exit(0));
        assert!(r.due(Hour) > 7300);
        r.invalid = true;
        assert!(r.failed() && r.due(Hour) <= 7300);
    }

    #[test]
    fn clock_repair_does_not_slide_the_deadline_or_erase_the_real_start() {
        let mut r = Record::default();
        r.begin(2_000_000, Week, false);
        r.finish(2_000_100, Outcome::Exit(0));
        r.correct_clock(100);
        r.correct_clock(200);
        assert_eq!(r.due(Week), 604_900);
        assert_eq!(r.started, 2_000_000);
        r.begin(604_900, Week, false);
        r.finish(300, Outcome::Signal(9));
        r.correct_clock(400);
        assert_eq!(r.due(Week), 1200);
    }

    #[test]
    fn the_notice_and_result_survive_a_restart() {
        let mut r = Record::default();
        for outcome in [
            Outcome::Never,
            Outcome::Running,
            Outcome::Exit(0),
            Outcome::Exit(255),
            Outcome::Signal(15),
            Outcome::Error,
        ] {
            r.outcome = outcome;
            r.notified = true;
            let line = r.to_string();
            assert_eq!(Record::parse(&line), Some(r));
            assert_eq!(Record::parse(line.trim()), None);
            assert_eq!(Record::parse(&(line + "extra\n")), None);
        }
    }
}
