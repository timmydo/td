//! Retain exact calendar names. Each directory pass needs only the newest
//! seven days and eight weeks in memory, however long pruning has been off.

use crate::{Error, Result};
use std::{fmt, fs, io, path::Path};
use td_civil::Civil;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub enum Label {
    Day(i32, u8, u8),
    Week(i64, u8),
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Day(y, m, d) => write!(f, "mail-{y:04}-{m:02}-{d:02}"),
            Self::Week(y, w) => write!(f, "mail-week-{y:04}-{w:02}"),
        }
    }
}

impl Label {
    fn parse(name: &str) -> Option<Self> {
        let value = if let Some(s) = name.strip_prefix("mail-week-") {
            let (year, week) = s.split_once('-')?;
            let year = year.parse::<i32>().ok()?;
            let week = week.parse::<u8>().ok()?;
            // December 28 is always in the year's last ISO week.
            let (_, last) = Civil::new(year, 12, 28, 0, 0, 0).iso_week()?;
            if !(1..=last).contains(&week) {
                return None;
            }
            Self::Week(i64::from(year), week)
        } else {
            let date = td_civil::parse_ymd(name.strip_prefix("mail-")?)?;
            Self::Day(date.year, date.month, date.day)
        };
        let mut buf = [0; "mail-week-0000-00".len()];
        let canonical = td_alloc::format_into(&mut buf, format_args!("{value}")).ok()?;
        (canonical == name).then_some(value)
    }
}

pub fn labels(now: i64) -> Result<(Label, Label)> {
    let bad_clock = || Error::Reason("check the clock, backup names require four-digit years");
    let date = td_civil::unix_to_civil_utc_checked(now).ok_or_else(bad_clock)?;
    let (year, week) = date.iso_week().ok_or_else(bad_clock)?;
    if !(0..=9999).contains(&date.year) || !(0..=9999).contains(&year) {
        return Err(bad_clock());
    }
    Ok((
        Label::Day(date.year, date.month, date.day),
        Label::Week(year, week),
    ))
}

pub fn visit<E: From<io::Error>>(
    directory: &Path,
    mut inspect: impl FnMut(Label, fs::DirEntry) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if let Some(label) = entry.file_name().to_str().and_then(Label::parse) {
            inspect(label, entry)?;
        }
    }
    Ok(())
}

fn include(keep: &mut [Option<Label>], label: Label) {
    let mut next = Some(label);
    for slot in keep {
        if *slot == next {
            break;
        }
        if *slot < next {
            std::mem::swap(slot, &mut next);
        }
    }
}

pub struct Retention {
    days: [Option<Label>; 7],
    weeks: [Option<Label>; 8],
}

impl Retention {
    pub fn plan(directory: &Path, today: Label, week: Label) -> Result<Self> {
        let mut plan = Self {
            days: [None; 7],
            weeks: [None; 8],
        };
        include(&mut plan.days, today);
        include(&mut plan.weeks, week);
        visit::<Error>(directory, |label, entry| {
            if !entry.file_type()?.is_file() {
                if label == today || label == week {
                    return Err(Error::Reason("a backup destination is not a regular file"));
                }
                return Ok(());
            }
            let (newest, slots): (_, &mut [_]) = match label {
                Label::Day(..) => (today, &mut plan.days),
                Label::Week(..) => (week, &mut plan.weeks),
            };
            if label > newest {
                return Err(Error::Reason(
                    "a newer backup exists, check the clock and backup names",
                ));
            }
            include(slots, label);
            Ok(())
        })?;
        Ok(plan)
    }

    pub fn prune(&self, directory: &Path) -> io::Result<()> {
        visit(directory, |label, entry| {
            let oldest = match label {
                Label::Day(..) => self.days.last(),
                Label::Week(..) => self.weeks.last(),
            };
            if oldest.is_some_and(|cutoff| Some(label) < *cutoff) && entry.file_type()?.is_file() {
                fs::remove_file(entry.path())?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn names_round_trip_through_week_year_boundaries() {
        for (day, week) in [
            ("2018-12-31", "2019-01"),
            ("2021-01-01", "2020-53"),
            ("2027-01-03", "2026-53"),
            ("2027-01-04", "2027-01"),
        ] {
            let date = td_civil::parse_ymd(day).unwrap();
            let (d, w) = labels(td_civil::civil_to_unix_utc(&date).unwrap()).unwrap();
            assert_eq!(d.to_string(), format!("mail-{day}"));
            assert_eq!(w.to_string(), format!("mail-week-{week}"));
            assert_eq!(Label::parse(&d.to_string()), Some(d));
            assert_eq!(Label::parse(&w.to_string()), Some(w));
        }
        for name in [
            "mail-2026-02-29",
            "mail-2027-1-01",
            "mail-2026-01-01.part",
            "mail-2026-01-01 ",
            "mail-week-2027-53",
            "mail-week-2027-00",
            "mail-week-2027-1",
            "mail-week-2027-+1",
            "mail-week-+123-01",
        ] {
            assert_eq!(Label::parse(name), None, "{name}");
        }
        assert!(labels(i64::MAX).is_err());
    }

    #[test]
    fn refuse_to_overwrite_a_newer_week_or_a_nonfile() -> Result<()> {
        let root = td_fs::TempDir::new("mail-rotation")?;
        let (day, week) = labels(0)?;
        for name in ["mail-1970-01-02", "mail-week-1970-02"] {
            fs::write(root.join(name), "newer")?;
            assert!(Retention::plan(&root, day, week).is_err());
            fs::remove_file(root.join(name))?;
        }
        symlink("elsewhere", root.join(day.to_string()))?;
        assert!(Retention::plan(&root, day, week).is_err());
        Ok(())
    }

    #[test]
    fn repeating_the_same_day_does_not_consume_an_extra_slot() -> Result<()> {
        let root = td_fs::TempDir::new("mail-same-day")?;
        for i in 1..=8 {
            fs::write(root.join(format!("mail-1970-02-{:02}", 11 + i)), [])?;
            fs::write(root.join(format!("mail-week-1970-{i:02}")), [])?;
        }
        let day = Label::Day(1970, 2, 19);
        let week = Label::Week(1970, 8);
        for _ in 0..2 {
            Retention::plan(&root, day, week)?.prune(&root)?;
        }
        assert!(!root.join("mail-1970-02-12").exists());
        assert!(root.join("mail-1970-02-13").exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 15);
        Ok(())
    }
}
