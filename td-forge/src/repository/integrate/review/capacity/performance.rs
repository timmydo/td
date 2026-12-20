//! Wall times are observations only. They never order attempts or affect eligibility.
use super::*;

#[derive(Default, Clone, Copy)]
pub(super) struct Machine {
    full: Stage,
    record: Stage,
}

#[derive(Default, Clone, Copy)]
struct Stage {
    passed: u32,
    failed: u32,
    open: u32,
    superseded: u32,
    canceled: u32,
    daily: u32,
    queue: Mean,
    run: Mean,
}

#[derive(Default, Clone, Copy)]
struct Mean {
    total: u128,
    count: u32,
}

fn elapsed(start: u64, end: u64) -> Option<u64> {
    (start != 0).then(|| end.checked_sub(start)).flatten()
}

struct Time(u64);

impl std::fmt::Display for Time {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            n if n < 1000 => write!(f, "{n} ms"),
            n if n < 60_000 => write!(f, "{}.{} s", n / 1000, n / 100 % 10),
            n => write!(f, "{}m {}s", n / 60_000, n / 1000 % 60),
        }
    }
}

impl Mean {
    fn add(&mut self, duration: Option<u64>) {
        if let Some(ms) = duration {
            self.total += u128::from(ms);
            self.count += 1;
        }
    }

    fn show(&self, page: &mut Page<'_, impl Reservations>, label: &str) -> Render {
        if let Some(ms) = self.total.checked_div(u128::from(self.count)) {
            let time = Time(ms as u64);
            page.markup(format_args!(" &middot; {label} {time} ({})", self.count))?;
        }
        Ok(())
    }
}

impl Stage {
    fn observe(
        &mut self,
        state: &str,
        eligible: u64,
        claim: u64,
        end: u64,
        now: u64,
    ) -> Result<(), Failure> {
        match state {
            "running" => self.open += 1,
            "superseded" => self.superseded += 1,
            "canceled" => self.canceled += 1,
            "pass" => self.passed += 1,
            "fail" => self.failed += 1,
            _ => return Err(invalid().into()),
        }
        self.queue.add(elapsed(eligible, claim));
        if matches!(state, "pass" | "fail") {
            self.run.add(elapsed(claim, end));
            if elapsed(end, now).is_some_and(|age| age < 86_400_000) {
                self.daily += 1;
            }
        }
        Ok(())
    }

    fn show(&self, page: &mut Page<'_, impl Reservations>, label: &str) -> Render {
        if self.passed + self.failed + self.open + self.superseded + self.canceled == 0 {
            return Ok(());
        }
        page.markup(format_args!(
            "<p><strong>{label}</strong> &middot; Completed in 24h &middot; {}<br>{} passed &middot; {} failed &middot; {} open &middot; {} superseded",
            self.daily, self.passed, self.failed, self.open, self.superseded
        ))?;
        if self.canceled > 0 {
            page.markup(format_args!(" &middot; {} canceled", self.canceled))?;
        }
        self.queue.show(page, "Mean queue")?;
        self.run.show(page, "Mean run")?;
        page.text("</p>")
    }
}

impl Machine {
    pub(super) fn show(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        self.full.show(page, "Full checks")?;
        self.record.show(page, "Result checks")
    }
}

pub(super) fn index(ordinal: u64) -> Result<usize, Failure> {
    ordinal
        .checked_sub(1)
        .and_then(|i| usize::try_from(i).ok())
        .ok_or_else(|| invalid().into())
}

pub(super) fn read(db: &mut Db<'_>, machines: &mut [Machine]) -> Result<(), Failure> {
    let now = checks::timestamp_ms();
    db.query("builder_window", &[], |row| {
        let m = machines
            .get_mut(index(number(&row, 0)?)?)
            .ok_or_else(invalid)?;
        let s = match text(&row, 1)? {
            "full" => &mut m.full,
            "record" => &mut m.record,
            _ => return Err(invalid().into()),
        };
        s.observe(
            text(&row, 2)?,
            number(&row, 3)?,
            number(&row, 4)?,
            number(&row, 5)?,
            now,
        )
    })
}

pub(super) fn times(
    page: &mut Page<'_, impl Reservations>,
    eligible: u64,
    claim: u64,
    end: u64,
) -> Render {
    if let Some(ms) = elapsed(eligible, claim) {
        page.markup(format_args!("<br>Waited {} for a builder", Time(ms)))?;
    }
    if let Some(ms) = elapsed(claim, end) {
        page.markup(format_args!("<br>Ran for {}", Time(ms)))?;
    }
    Ok(())
}

/// How long an open attempt has run so far.
pub(super) fn running(page: &mut Page<'_, impl Reservations>, claim: u64) -> Render {
    if let Some(ms) = elapsed(claim, checks::timestamp_ms()) {
        page.markup(format_args!("<br>Running for {}", Time(ms)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confirmed_verdicts_count_and_bad_clocks_omit_durations() {
        let mut s = Stage::default();
        let now = 86_400_100;
        assert!(s.observe("running", 100, 200, 0, now).is_ok());
        assert!(s.observe("superseded", 0, 50, 0, now).is_ok());
        assert!(s.observe("pass", 500, 400, 500, now).is_ok());
        assert!(s.observe("fail", 40, 80, 100, now).is_ok());
        assert!(s.observe("pass", 20, 200, 0, now).is_ok());
        assert!(s.observe("fail", 50, 300, 200, now).is_ok());
        assert!(s.observe("pass", 1, 1, now + 1, now).is_ok());
        assert_eq!(
            (s.passed, s.failed, s.open, s.superseded, s.daily),
            (3, 2, 1, 1, 2)
        );
        assert_eq!((s.queue.count, s.queue.total), (5, 570));
        assert_eq!((s.run.count, s.run.total), (3, 120 + u128::from(now)));
    }

    #[test]
    fn display_units_and_invalid_ordinal() {
        for (ms, text) in [
            (0, "0 ms"),
            (999, "999 ms"),
            (1000, "1.0 s"),
            (59_999, "59.9 s"),
            (60_000, "1m 0s"),
        ] {
            assert_eq!(Time(ms).to_string(), text);
        }
        assert!(index(0).is_err());
    }

    #[test]
    fn queue_skips_prerequisite_time_and_preserves_reused_passes() {
        assert_eq!(pool::eligible(true, 500, None), 0);
        assert_eq!(pool::eligible(false, 500, None), 500);
        assert_eq!(pool::eligible(false, 500, Some(300)), 500);
        assert_eq!(pool::eligible(false, 500, Some(700)), 700);
        assert_eq!(pool::eligible(false, 0, Some(700)), 0);
        assert_eq!(pool::eligible(false, 500, Some(0)), 0);
    }
}
