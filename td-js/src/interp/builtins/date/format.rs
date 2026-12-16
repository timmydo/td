//! Date strings in English, with the numeric offset in local time.

use super::super::super::{ErrorKind, Piece};
use super::{fault, offset, Engine, Host, Parts, Value, N, X};
use core::fmt::{self, Write};
use td_alloc::SmallText;

pub(super) const MONTHS: &[&str] = &[
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
pub(super) const DAYS: &[&str] = &["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

// All forms are shorter than 48 ASCII bytes, including extended years.
struct Text(SmallText<48>);

impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.try_push_str(s).map_err(|_| fmt::Error)
    }
}

impl Engine {
    pub(super) fn date_string(&mut self, h: &dyn Host, n: N, time: Option<i64>) -> X<Value> {
        let Some(t) = time else {
            if n == N::DateToISOString {
                return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid time value")]));
            }
            return Ok(self.heap.alloc_str("Invalid Date")?.into());
        };
        let zone = if matches!(n, N::DateToUTCString | N::DateToISOString) {
            0
        } else {
            offset(h, t)
        };
        let mut out = Text(SmallText::new());
        write_date(&mut out, n, Parts::new(t + zone * 1000), zone).map_err(|_| fault())?;
        Ok(self.heap.alloc_str(out.0.as_str())?.into())
    }
}

fn write_date(out: &mut Text, n: N, p: Parts, zone: i64) -> fmt::Result {
    let Parts {
        year,
        month,
        date,
        weekday,
        hour,
        minute,
        second,
        ms,
    } = p;
    let day = DAYS.get(weekday as usize).ok_or(fmt::Error)?;
    let mon = MONTHS.get(usize::from(month - 1)).ok_or(fmt::Error)?;
    match n {
        N::DateToISOString => {
            if (0..=9999).contains(&year) {
                write!(out, "{year:04}")?;
            } else {
                write!(out, "{year:+07}")?;
            }
            write!(
                out,
                "-{month:02}-{date:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z"
            )
        }
        N::DateToLocaleString | N::DateToLocaleDateString | N::DateToLocaleTimeString => {
            if n != N::DateToLocaleTimeString {
                let y = if year > 0 { year } else { 1 - year };
                write!(out, "{month}/{date}/{y}")?;
            }
            if n == N::DateToLocaleString {
                out.write_str(", ")?;
            }
            if n != N::DateToLocaleDateString {
                let h = (hour + 11) % 12 + 1;
                let period = if hour < 12 { "AM" } else { "PM" };
                write!(out, "{h}:{minute:02}:{second:02} {period}")?;
            }
            Ok(())
        }
        _ => {
            let utc = n == N::DateToUTCString;
            if n != N::DateToTimeString {
                if utc {
                    write!(out, "{day}, {date:02} {mon} ")?;
                } else {
                    write!(out, "{day} {mon} {date:02} ")?;
                }
                if year < 0 {
                    out.write_str("-")?;
                }
                write!(out, "{:04}", year.abs())?;
                if n == N::DateToDateString {
                    return Ok(());
                }
                out.write_str(" ")?;
            }
            write!(out, "{hour:02}:{minute:02}:{second:02} GMT")?;
            if !utc {
                let sign = if zone < 0 { '-' } else { '+' };
                let z = zone.abs();
                write!(out, "{sign}{:02}{:02}", z / 3600, z / 60 % 60)?;
            }
            Ok(())
        }
    }
}
