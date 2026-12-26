//! Fixed, process-local diagnostic counters. No observation grants authority.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum Phase {
    HttpAuth,
    HttpApi,
    HttpDownload,
    HttpUpload,
    HttpSession,
    HttpOther,
    SmtpAdmission,
    SmtpCommit,
    HttpTls,
    HttpBodyBusy,
    HttpAuthRefused,
    SmtpData,
    SmtpCommitWait,
    JmapEmailGet,
    JmapWorkIo,
    JmapWorkRecords,
    JmapWorkOutput,
    JmapWorkDeadline,
    JmapWorkOther,
    JmapHeaders,
    JmapStructure,
    JmapPreview,
    JmapBodyValues,
    JmapSearch,
    ResponseLedgerLock,
    ResponseLedgerQuota,
    SmtpRateRefused,
    SmtpAuthenticationWait,
    SmtpFinalReply,
}
impl Phase {
    pub const ALL: &'static [Self] = &[
        Self::HttpAuth,
        Self::HttpApi,
        Self::HttpDownload,
        Self::HttpUpload,
        Self::HttpSession,
        Self::HttpOther,
        Self::SmtpAdmission,
        Self::SmtpCommit,
        Self::HttpTls,
        Self::HttpBodyBusy,
        Self::HttpAuthRefused,
        Self::SmtpData,
        Self::SmtpCommitWait,
        Self::JmapEmailGet,
        Self::JmapWorkIo,
        Self::JmapWorkRecords,
        Self::JmapWorkOutput,
        Self::JmapWorkDeadline,
        Self::JmapWorkOther,
        Self::JmapHeaders,
        Self::JmapStructure,
        Self::JmapPreview,
        Self::JmapBodyValues,
        Self::JmapSearch,
        Self::ResponseLedgerLock,
        Self::ResponseLedgerQuota,
        Self::SmtpRateRefused,
        Self::SmtpAuthenticationWait,
        Self::SmtpFinalReply,
    ];
    pub const fn code(self) -> &'static str {
        match self {
            Self::HttpAuth => "http_auth",
            Self::HttpApi => "http_api",
            Self::HttpDownload => "http_download",
            Self::HttpUpload => "http_upload",
            Self::HttpSession => "http_session",
            Self::HttpOther => "http_other",
            Self::SmtpAdmission => "smtp_admission",
            Self::SmtpCommit => "smtp_commit",
            Self::HttpTls => "http_tls",
            Self::HttpBodyBusy => "http_body_busy",
            Self::HttpAuthRefused => "http_auth_refused",
            Self::SmtpData => "smtp_data",
            Self::SmtpCommitWait => "smtp_commit_wait",
            Self::JmapEmailGet => "jmap_email_get",
            Self::JmapWorkIo => "jmap_work_io",
            Self::JmapWorkRecords => "jmap_work_records",
            Self::JmapWorkOutput => "jmap_work_output",
            Self::JmapWorkDeadline => "jmap_work_deadline",
            Self::JmapWorkOther => "jmap_work_other",
            Self::JmapHeaders => "jmap_headers",
            Self::JmapStructure => "jmap_structure",
            Self::JmapPreview => "jmap_preview",
            Self::JmapBodyValues => "jmap_body_values",
            Self::JmapSearch => "jmap_search",
            Self::ResponseLedgerLock => "response_ledger_lock",
            Self::ResponseLedgerQuota => "response_ledger_quota",
            Self::SmtpRateRefused => "smtp_rate_refused",
            Self::SmtpAuthenticationWait => "smtp_authentication_wait",
            Self::SmtpFinalReply => "smtp_final_reply",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Success,
    Failed,
    Busy,
    Unavailable,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sample {
    pub calls: u64,
    pub failures: u64,
    pub busy: u64,
    pub unavailable: u64,
    pub total_us: u64,
    pub max_us: u64,
    pub lost: u64,
}
struct Cell {
    sample: Mutex<Sample>,
    lost: AtomicU64,
}
impl Cell {
    const fn new() -> Self {
        Self {
            sample: Mutex::new(Sample {
                calls: 0,
                failures: 0,
                busy: 0,
                unavailable: 0,
                total_us: 0,
                max_us: 0,
                lost: 0,
            }),
            lost: AtomicU64::new(0),
        }
    }
    fn record(&self, duration: Duration, outcome: Outcome) {
        let Ok(mut sample) = self.sample.try_lock() else {
            let _ = self
                .lost
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_add(1))
                });
            return;
        };
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        sample.calls = sample.calls.saturating_add(1);
        sample.failures = sample
            .failures
            .saturating_add(u64::from(outcome == Outcome::Failed));
        sample.busy = sample
            .busy
            .saturating_add(u64::from(outcome == Outcome::Busy));
        sample.unavailable = sample
            .unavailable
            .saturating_add(u64::from(outcome == Outcome::Unavailable));
        sample.total_us = sample.total_us.saturating_add(micros);
        sample.max_us = sample.max_us.max(micros);
    }
    #[cfg(test)]
    fn snapshot(&self) -> Option<Sample> {
        let mut sample = *self.sample.try_lock().ok()?;
        sample.lost = self.lost.load(Ordering::Relaxed);
        Some(sample)
    }
}
// Length is the enum's fixed index domain, not an independently maintained list.
static CELLS: [Cell; Phase::ALL.len()] = [const { Cell::new() }; Phase::ALL.len()];
pub fn record(phase: Phase, duration: Duration, outcome: Outcome) {
    if let Some(cell) = CELLS.get(phase as usize) {
        cell.record(duration, outcome);
    }
}
#[cfg(test)]
pub(crate) fn snapshot(phase: Phase) -> Option<Sample> {
    CELLS.get(phase as usize).and_then(Cell::snapshot)
}
/// Start at an operation boundary, never in per-byte or driver polling loops.
pub struct Timer {
    phase: Phase,
    start: Instant,
    outcome: Outcome,
}
impl Timer {
    pub fn start(phase: Phase) -> Self {
        Self {
            phase,
            start: Instant::now(),
            outcome: Outcome::Failed,
        }
    }
    pub fn succeeded(&mut self) {
        self.outcome = Outcome::Success;
    }
    pub fn finish(mut self, outcome: Outcome) {
        self.outcome = outcome;
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        record(self.phase, self.start.elapsed(), self.outcome);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    /// Exact counter assertions need a process with no competing writers or readers.
    pub(crate) fn with_isolated_counters(check: impl FnOnce()) {
        const CHILD_CASE: &str = "TD_MTA_COUNTER_TEST_CASE";
        let thread = std::thread::current();
        let case = thread.name().unwrap();
        if std::env::var(CHILD_CASE).as_deref() == Ok(case) {
            check();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", case, "--format=terse"])
            .env(CHILD_CASE, case)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout
                    .lines()
                    .any(|line| line.starts_with("test result: ok. 1 passed;")),
            "{case}: {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn cumulative_observations_survive_snapshots_and_saturate() {
        let cell = Cell::new();
        cell.record(Duration::from_micros(50), Outcome::Success);
        cell.record(Duration::from_micros(150), Outcome::Busy);
        cell.record(Duration::from_micros(100), Outcome::Failed);
        let sample = cell.snapshot().unwrap();
        assert_eq!(
            sample,
            Sample {
                calls: 3,
                failures: 1,
                busy: 1,
                unavailable: 0,
                total_us: 300,
                max_us: 150,
                lost: 0
            }
        );
        assert_eq!(cell.snapshot(), Some(sample));
        *cell.sample.lock().unwrap() = Sample {
            calls: u64::MAX,
            total_us: u64::MAX,
            ..sample
        };
        cell.record(Duration::MAX, Outcome::Success);
        let saturated = cell.snapshot().unwrap();
        assert_eq!(saturated.calls, u64::MAX);
        assert_eq!(saturated.total_us, u64::MAX);
        assert_eq!(saturated.max_us, u64::MAX);
    }
    #[test]
    fn busy_counter_never_waits_for_a_sample_lock() {
        let cell = Cell::new();
        let guard = cell.sample.lock().unwrap();
        cell.record(Duration::ZERO, Outcome::Success);
        assert_eq!(cell.snapshot(), None);
        drop(guard);
        assert_eq!(cell.snapshot().unwrap().lost, 1);
        assert_eq!(cell.snapshot().unwrap().calls, 0);
    }
    #[test]
    fn phase_table_is_complete_unique_and_small() {
        assert!(std::mem::size_of_val(&CELLS) <= 4096);
        for (index, phase) in Phase::ALL.iter().enumerate() {
            assert_eq!(*phase as usize, index);
            assert_eq!(
                Phase::ALL
                    .iter()
                    .filter(|p| p.code() == phase.code())
                    .count(),
                1
            );
        }
    }
}
