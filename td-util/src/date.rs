//! Render civil time from td's TZif reader. Never set the system clock.
use crate::allocation::{self, Alloc};
use crate::text::{Error, Work};
use std::ffi::OsString;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};
use td_civil::{Civil, Zone};

fn instant(s: &str, z: &Zone) -> Option<(i64, u32)> {
    if let Some(epoch) = s.strip_prefix('@') {
        let (whole, frac) = epoch.split_once('.').unwrap_or((epoch, ""));
        let mut seconds = whole.parse::<i64>().ok()?;
        if frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut nanos = frac.bytes().fold(0u32, |n, b| n * 10 + u32::from(b - b'0'))
            * 10u32.pow(9 - frac.len() as u32);
        if whole.starts_with('-') && nanos != 0 {
            seconds = seconds.checked_sub(1)?;
            nanos = 1_000_000_000 - nanos;
        }
        return Some((seconds, nanos));
    }
    z.parse_timestamp(s)
}

fn render(out: &mut dyn Write, fmt: &str, seconds: i64, nanos: u32, zone: &Zone) -> Work {
    const MONTHS: &[&str] = &[
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const DAYS: &[&str] = &[
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let (c, off) = zone.to_local(seconds);
    let t = seconds
        .checked_add(i64::from(off))
        .ok_or_else(|| Error::Usage("date out of range"))?;
    if td_civil::unix_to_civil_utc_checked(t).is_none() {
        return Err(Error::Usage("date out of range"));
    }
    let weekday = (t.div_euclid(86400) + 4).rem_euclid(7);
    let day = DAYS
        .get(weekday as usize)
        .ok_or(Error::Usage("date out of range"))?;
    let month = MONTHS
        .get(usize::from(c.month).saturating_sub(1))
        .ok_or(Error::Usage("date out of range"))?;
    let mut chars = fmt.chars();
    let Civil {
        year: y,
        month: m,
        day: d,
        hour: h,
        minute: min,
        second: s,
    } = c;
    let mut put = |args: std::fmt::Arguments<'_>| out.write_fmt(args);
    let digits = if y < 0 { 5 } else { 4 };
    while let Some(ch) = chars.next() {
        if ch != '%' {
            put(format_args!("{ch}"))?;
            continue;
        }
        let mut spec = chars.next();
        let mut width = None;
        if let Some(digit) = spec.and_then(|x| x.to_digit(10)) {
            width = Some(digit as usize);
            spec = chars.next();
        }
        let colon = spec == Some(':');
        if colon {
            spec = chars.next();
        }
        if (width.is_some() && spec != Some('N')) || (colon && spec != Some('z')) {
            return Err(Error::Usage("unsupported date modifier"));
        }
        match spec {
            Some('%') => put(format_args!("%"))?,
            Some('n') => put(format_args!("\n"))?,
            Some('t') => put(format_args!("\t"))?,
            Some('G' | 'V') => {
                let (year, week) = c.iso_week().ok_or(Error::Usage("date out of range"))?;
                if spec == Some('G') {
                    let digits = if year < 0 { 5 } else { 4 };
                    put(format_args!("{year:0digits$}"))?;
                } else {
                    put(format_args!("{week:02}"))?;
                }
            }
            Some('Y') => put(format_args!("{y:0digits$}"))?,
            Some('y') => put(format_args!("{:02}", y.rem_euclid(100)))?,
            Some('m') => put(format_args!("{m:02}"))?,
            Some('d') => put(format_args!("{d:02}"))?,
            Some('e') => put(format_args!("{d:2}"))?,
            Some('H') => put(format_args!("{h:02}"))?,
            Some('M') => put(format_args!("{min:02}"))?,
            Some('S') => put(format_args!("{s:02}"))?,
            Some('I') => put(format_args!("{:02}", (h + 11) % 12 + 1))?,
            Some('p') => put(format_args!("{}", if h < 12 { "AM" } else { "PM" }))?,
            Some('F') => put(format_args!("{y:0digits$}-{m:02}-{d:02}"))?,
            Some('D') => put(format_args!("{m:02}/{d:02}/{:02}", y.rem_euclid(100)))?,
            Some('T') => put(format_args!("{h:02}:{min:02}:{s:02}"))?,
            Some('R') => put(format_args!("{h:02}:{min:02}"))?,
            Some('s') => put(format_args!("{seconds}"))?,
            Some('N') => {
                let places = width.filter(|&n| n != 0).unwrap_or(9);
                put(format_args!(
                    "{:0places$}",
                    nanos / 10u32.pow(9 - places as u32)
                ))?
            }
            Some('A') => put(format_args!("{day}"))?,
            Some('a') => put(format_args!("{day:.3}"))?,
            Some('B') => put(format_args!("{month}"))?,
            Some('b' | 'h') => put(format_args!("{month:.3}"))?,
            Some('w') => put(format_args!("{weekday}"))?,
            Some('u') => put(format_args!("{}", (weekday + 6) % 7 + 1))?,
            Some('j') => {
                let start = td_civil::civil_to_unix_utc(&Civil::new(y, 1, 1, 0, 0, 0))
                    .ok_or(Error::Usage("date out of range"))?;
                put(format_args!("{:03}", (t - start) / 86400 + 1))?
            }
            Some('Z') if off == 0 => put(format_args!("UTC"))?,
            Some('z' | 'Z') => {
                let minutes = off.unsigned_abs() / 60;
                put(format_args!(
                    "{}{:02}{}{:02}",
                    if off < 0 { "-" } else { "+" },
                    minutes / 60,
                    if colon { ":" } else { "" },
                    minutes % 60
                ))?
            }
            _ => return Err(Error::Usage("unsupported date format")),
        }
    }
    Ok(())
}

fn zone(utc: bool) -> Work<Zone> {
    if utc {
        return Ok(Zone::utc());
    }
    let mut scratch = [0; td_civil::tzif::MAX_BYTES];
    let tz = match std::env::var("TZ") {
        Ok(tz) => tz,
        Err(std::env::VarError::NotPresent) => return Ok(td_civil_std::local_zone(&mut scratch)),
        Err(_) => return Err(Error::Usage("invalid TZ")),
    };
    if tz == ":" {
        return Ok(td_civil_std::local_zone(&mut scratch));
    }
    let name = tz.strip_prefix(':').unwrap_or(&tz);
    if matches!(
        name,
        "" | "UTC" | "UTC0" | "GMT" | "GMT0" | "Etc/UTC" | "Etc/GMT"
    ) {
        return Ok(Zone::utc());
    }
    // Linux limits a pathname to 4096 bytes including its terminator.
    let mut storage = [0; 4095];
    let path = if name.starts_with('/') {
        name
    } else {
        if name.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return Err(Error::Usage("invalid TZ"));
        }
        allocation::format_into(&mut storage, format_args!("/etc/zoneinfo/{name}"))
            .map_err(|_| Error::Usage("TZ path too long"))?
    };
    td_civil_std::zone_from_file(std::path::Path::new(path), &mut scratch)
        .ok_or(Error::Usage("unknown or unsupported TZ"))
}

enum Source<'a> {
    Input(&'a str),
    Reference(&'a std::ffi::OsStr),
}

fn execute(args: &[OsString], out: &mut dyn Write) -> Work<u8> {
    let usage = || Error::Usage("usage: date [-u] [-d DATE | -r FILE] [+FORMAT]");
    let mut utc = false;
    let mut end = false;
    let mut format = None;
    let mut source = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        use std::os::unix::ffi::OsStrExt;
        if !end && arg != "-r" {
            if let Some(path) = arg
                .as_bytes()
                .strip_prefix(b"--reference=")
                .or_else(|| arg.as_bytes().strip_prefix(b"-r"))
            {
                if source.is_some() {
                    return Err(usage());
                }
                source = Some(Source::Reference(std::ffi::OsStr::from_bytes(path)));
                continue;
            }
        }
        let arg = arg.to_str().ok_or_else(usage)?;
        let next = match arg {
            s if s.starts_with('+') => s.strip_prefix('+').ok_or_else(usage)?,
            _ if end => return Err(usage()),
            "--" => {
                end = true;
                continue;
            }
            "-u" | "--utc" | "--universal" => {
                utc = true;
                continue;
            }
            "-R" | "--rfc-email" => "%a, %d %b %Y %T %z",
            "-I" | "--iso-8601" => "%F",
            "-Iseconds" | "--iso-8601=seconds" => "%FT%T%:z",
            _ if source.is_some() => return Err(usage()),
            "-d" | "--date" => {
                source = Some(Source::Input(
                    args.next().and_then(|arg| arg.to_str()).ok_or_else(usage)?,
                ));
                continue;
            }
            "-r" | "--reference" => {
                source = Some(Source::Reference(args.next().ok_or_else(usage)?));
                continue;
            }
            s => {
                source = Some(Source::Input(
                    s.strip_prefix("--date=")
                        .or_else(|| s.strip_prefix("-d"))
                        .ok_or_else(usage)?,
                ));
                continue;
            }
        };
        if format.is_some() {
            return Err(usage());
        }
        format = Some(next);
    }
    let fmt = format.unwrap_or("%a %b %e %T %Z %Y");
    let zone = zone(utc)?;
    let (seconds, nanos) = match source {
        Some(Source::Input(s)) => instant(s, &zone).ok_or(Error::Usage("invalid date"))?,
        other => {
            let time = if let Some(Source::Reference(path)) = other {
                std::fs::metadata(path)?.modified()?
            } else {
                SystemTime::now()
            };
            let ns = match time.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(e) => -(e.duration().as_nanos() as i128),
            };
            (
                i64::try_from(ns.div_euclid(1_000_000_000)).map_err(|_| usage())?,
                ns.rem_euclid(1_000_000_000) as u32,
            )
        }
    };
    // Validate even a trailing modifier before emitting a prefix.
    render(&mut std::io::sink(), fmt, seconds, nanos, &zone)?;
    render(out, fmt, seconds, nanos, &zone)?;
    writeln!(out)?;
    Ok(0)
}

pub fn run(_: &Alloc, args: &[OsString]) -> Result<u8, String> {
    if let Some(info) = crate::text::info(args, "date", "[-u] [-d DATE | -r FILE] [+FORMAT]") {
        return info;
    }
    crate::text::run("date", |out| execute(args, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_fraction_and_weekday() -> Result<(), String> {
        let utc = Zone::utc();
        assert_eq!(instant("@-0.25", &utc), Some((-1, 750000000)));
        let mut out = Vec::new();
        render(&mut out, "%a %F %T.%3N %:z", 0, 123456789, &utc).map_err(|e| e.to_string())?;
        assert_eq!(out, b"Thu 1970-01-01 00:00:00.123 +00:00");
        Ok(())
    }

    #[test]
    fn iso_weeks_cross_the_calendar_year() -> Result<(), String> {
        let mut out = Vec::new();
        for (seconds, want) in [
            (-86_400, "1969-12-31 1970-01"),
            (1_609_459_200, "2021-01-01 2020-53"),
            (1_609_718_400, "2021-01-04 2021-01"),
            (1_735_516_800, "2024-12-30 2025-01"),
        ] {
            out.clear();
            render(&mut out, "%F %G-%V", seconds, 0, &Zone::utc()).map_err(|e| e.to_string())?;
            assert_eq!(out, want.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn date_needs_no_output_reservations() {
        let args = ["-u", "-d@0", "+%F %T.%N"].map(OsString::from);
        assert_eq!(run(&Alloc::new(0), &args), Ok(0));
        assert_eq!(run(&Alloc::new(0), &["--bad".into()]), Ok(1));
    }
}
