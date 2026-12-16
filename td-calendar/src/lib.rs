//! Time arithmetic for callers that supply their own dates and monotonic ticks.
#![no_std]
#![forbid(unsafe_code)]

mod gregorian;
pub mod monotonic;
pub use gregorian::{civil_from_days, days_from_civil, leap, month_days, weekday_from_days};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_length_follows_century_leap_rules() {
        for (year, leap_year) in [(1900, false), (2000, true), (2024, true), (2100, false)] {
            assert_eq!(leap(year), leap_year);
            assert_eq!(month_days(year, 2), Some(if leap_year { 29 } else { 28 }));
        }
        for month in (13..=u8::MAX).chain([0]) {
            assert_eq!(month_days(2000, month), None);
        }
    }

    #[test]
    fn signed_days_round_trip_through_the_gregorian_cycle() {
        for day in (-146_097..=146_097).chain([i64::MIN, i64::MAX]) {
            let (year, month, date) = civil_from_days(day);
            assert_eq!(days_from_civil(year, month, date), i128::from(day));
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday_from_days(-4), 0);
        assert_eq!(weekday_from_days(-5), 6);
        assert_eq!(weekday_from_days(0), 4);
        assert_eq!(weekday_from_days(146_097), 4);
    }
}
