//! Proleptic Gregorian arithmetic on signed Unix days.

pub fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Length of a month, or `None` if `month` is not 1..=12.
pub fn month_days(year: i64, month: u8) -> Option<u8> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// Signed Unix days of a proleptic Gregorian date (Hinnant).
/// The caller supplies a valid month and day.
pub fn days_from_civil(year: i64, month: u8, day: u8) -> i128 {
    let year = i128::from(year) - i128::from(month <= 2);
    let era = year.div_euclid(400);
    let y = year.rem_euclid(400);
    let m = i128::from(month) + if month > 2 { -3 } else { 9 };
    era * 146_097 + y * 365 + y / 4 - y / 100 + (153 * m + 2) / 5 + i128::from(day) - 1 - 719_468
}

/// Proleptic Gregorian civil date from signed Unix days.
pub fn civil_from_days(days: i64) -> (i64, u8, u8) {
    // Wide arithmetic also admits the complete signed-day input range.
    let shifted = i128::from(days) + 719_468;
    let era = shifted.div_euclid(146_097);
    let d = shifted.rem_euclid(146_097);
    let y = (d - d / 1460 + d / 36_524 - d / 146_096) / 365;
    let day_of_year = d - (365 * y + y / 4 - y / 100);
    let m = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    (
        (y + era * 400 + i128::from(month <= 2)) as i64,
        month as u8,
        day as u8,
    )
}

/// Weekday of a signed Unix day, with Sunday zero and Thursday four.
pub fn weekday_from_days(days: i128) -> u8 {
    ((days.rem_euclid(7) + 4) % 7) as u8
}
