//! Gregorian fields, TimeClip and the two directions of zone conversion.

use super::Host;
use td_calendar::{civil_from_days, days_from_civil, weekday_from_days};
use td_math::f64 as m;

pub(super) const MAX_OFFSETS: usize = 258;
const LIMIT: i64 = 8_640_000_000_000_000;
const DAY: i64 = 86_400_000;

pub(super) fn clip(n: f64) -> Option<i64> {
    ((-LIMIT as f64..=LIMIT as f64).contains(&n)).then_some(n as i64)
}

pub(super) fn offset(host: &dyn Host, time: i64) -> i64 {
    i64::from(host.utc_offset_seconds(time.div_euclid(1000)))
}

pub(super) fn local_time(host: &dyn Host, time: i64) -> i64 {
    time + offset(host, time) * 1000
}

/// UTC (§21.4.1). Try each zone offset, taking the earlier instant
/// when a backward transition repeats the requested local time.
fn utc(host: &dyn Host, wall: i64) -> i64 {
    let second = wall.div_euclid(1000);
    let base = offset(host, wall);
    let mut earliest = None;
    let mut low = second - base;
    let mut high = low;
    for off in core::iter::once(base).chain(
        host.time_zone_offsets()
            .iter()
            .take(MAX_OFFSETS)
            .copied()
            .map(i64::from),
    ) {
        let instant = second - off;
        if i64::from(host.utc_offset_seconds(instant)) == off {
            earliest = Some(earliest.map_or(instant, |t: i64| t.min(instant)));
        }
        low = low.min(instant);
        high = high.max(instant);
    }
    if let Some(t) = earliest {
        return t * 1000 + wall.rem_euclid(1000);
    }
    // A forward jump skipped this time. At the lower bound even
    // the largest offset lands before the gap, at the upper even
    // the smallest lands after it. Use the offset just before it.
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if mid + i64::from(host.utc_offset_seconds(mid)) < second {
            low = mid;
        } else {
            high = mid;
        }
    }
    wall - i64::from(host.utc_offset_seconds(low)) * 1000
}

pub(super) fn full_year(year: f64) -> f64 {
    let y = m::trunc(year);
    if (0.0..=99.0).contains(&y) {
        y + 1900.0
    } else {
        y
    }
}

/// MakeDay needs the mathematical quotient before the year addition.
/// A rounded Number division can cross the next year boundary.
fn normalize(year: f64, month: f64) -> Option<(i64, u8)> {
    if !year.is_finite() || !month.is_finite() {
        return None;
    }
    if !(i128::MIN as f64..i128::MAX as f64).contains(&month) {
        // Here adjacent Numbers are over 12 * i64::MAX apart. Only
        // exact cancellation can return the year to calendar range.
        return (month % 12.0 == 0.0 && month / 12.0 == -year).then_some((0, 1));
    }
    let m = month as i128;
    let y = (year as i128).checked_add(m.div_euclid(12))?;
    Some((i64::try_from(y).ok()?, m.rem_euclid(12) as u8 + 1))
}

/// MakeDay, MakeTime, MakeDate. Out-of-range fields can cancel.
pub(super) fn make(host: &dyn Host, fields: [f64; 7], local: bool) -> Option<i64> {
    let [year, month, day, hour, minute, second, ms] = fields.map(m::trunc);
    let (y, month) = normalize(year, month)?;
    let days = days_from_civil(y, month, 1) as f64 + day - 1.0;
    let clock = hour * 3_600_000.0 + minute * 60_000.0 + second * 1000.0 + ms;
    let wall = days * DAY as f64 + clock;
    if !local {
        return clip(wall);
    }
    // Local times just beyond TimeClip can convert to valid instants.
    const MAX_WALL: i64 = LIMIT + (1_i64 << 31) * 1000;
    if !(-MAX_WALL as f64..=MAX_WALL as f64).contains(&wall) {
        return None;
    }
    clip(utc(host, wall as i64) as f64)
}

pub(super) struct Parts {
    pub year: i64,
    pub month: u8,
    pub date: u8,
    pub weekday: u8,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    pub ms: i64,
}

impl Parts {
    pub fn new(t: i64) -> Self {
        let days = t.div_euclid(DAY);
        let (year, month, date) = civil_from_days(days);
        let clock = t.rem_euclid(DAY);
        Self {
            year,
            month,
            date,
            weekday: weekday_from_days(i128::from(days)),
            hour: clock / 3_600_000,
            minute: clock / 60_000 % 60,
            second: clock / 1000 % 60,
            ms: clock % 1000,
        }
    }

    pub fn fields(&self) -> [f64; 7] {
        [
            self.year as f64,
            f64::from(self.month - 1),
            f64::from(self.date),
            self.hour as f64,
            self.minute as f64,
            self.second as f64,
            self.ms as f64,
        ]
    }
}
