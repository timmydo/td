//! Decode procfs records and display process columns.
use core::fmt;
/// procfs reports CPU time in USER_HZ, which Linux fixes at 100 for /proc
/// regardless of the kernel's internal CONFIG_HZ.
pub const USER_HZ: u64 = 100;

/// Selection/format letters accepted and ignored, in both the `-ef` (clustered
/// SysV) and `aux` (BSD, no dash) spellings.
const ACCEPTED_SYSV: &str = "eAf";
const ACCEPTED_BSD: &str = "aux";

/// `-ef` is one argument, not two -- rejecting the clustered form would break the
/// single most common way `ps` is invoked from a script.
pub fn accept_flags(arg: &str) -> bool {
    match arg.strip_prefix('-') {
        Some(rest) => !rest.is_empty() && rest.chars().all(|c| ACCEPTED_SYSV.contains(c)),
        None => !arg.is_empty() && arg.chars().all(|c| ACCEPTED_BSD.contains(c)),
    }
}

pub fn boot_time(stat: &str) -> Option<u64> {
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("btime") {
            let value = fields.next()?.parse().ok()?;
            return fields.next().is_none().then_some(value);
        }
    }
    None
}

pub struct Stat {
    pub state: char,
    pub tty_nr: u64,
    pub ticks: u64,
    pub start_ticks: Option<u64>,
}

/// /proc/<pid>/stat is `pid (comm) state ...`. `comm` is unquoted and may itself
/// contain spaces or a `)`, so the split point is the LAST `)` in the record --
/// splitting on whitespace from the left mis-parses any process whose name has a
/// space in it (`kworker/0:1-events` is fine, `(sd-pam)` is not).
///
/// A field that will not parse degrades that COLUMN, it does not drop the row:
/// an all-or-nothing parse means one odd field silently removes a process from
/// the table, which is the opposite of what a diagnostics tool should do.
pub fn parse_stat(stat: &str) -> Option<Stat> {
    let close = stat.bytes().rposition(|b| b == b')')?;
    let rest = stat.get(close + 1..)?;
    // Fields 3, 7, 14, 15 and 22. Consume each slot even on parse failure.
    let mut fields = rest.split_whitespace();
    let state = fields.next().and_then(|s| s.chars().next()).unwrap_or('?');
    let mut number = |skip| fields.nth(skip).and_then(|s| s.parse::<u64>().ok());
    let tty_nr = number(3).unwrap_or(0);
    let ticks = number(6)
        .unwrap_or(0)
        .saturating_add(number(0).unwrap_or(0));
    Some(Stat {
        state,
        tty_nr,
        ticks,
        start_ticks: number(6),
    })
}

pub fn comm(stat: &str) -> Option<&str> {
    let open = stat.bytes().position(|b| b == b'(')?;
    let close = stat.bytes().rposition(|b| b == b')')?;
    stat.get(open + 1..close)
}

/// A kernel thread has an empty cmdline and displays its comm in brackets.
pub struct CommandLine<'a>(pub &'a str, pub Option<&'a str>);
impl fmt::Display for CommandLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut args = self.0.split('\0').filter(|s| !s.is_empty());
        let Some(first) = args.next() else {
            return write!(f, "[{}]", self.1.unwrap_or("?"));
        };
        f.write_str(first)?;
        for arg in args {
            f.write_str(" ")?;
            f.write_str(arg)?;
        }
        Ok(())
    }
}

pub struct Terminal(pub u64);
impl fmt::Display for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tty_nr = self.0;
        let major = (tty_nr >> 8) & 0xfff;
        let minor = (tty_nr & 0xff) | ((tty_nr >> 12) & 0xfff00);
        match major {
            4 if minor >= 64 => write!(f, "ttyS{}", minor - 64),
            4 => write!(f, "tty{minor}"),
            5 if minor == 1 => f.write_str("console"),
            136..=143 => write!(f, "pts/{}", minor.saturating_add((major - 136) * 256)),
            _ => f.write_str("?"),
        }
    }
}

pub struct CpuTime(pub u64);
impl fmt::Display for CpuTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0 / USER_HZ;
        write!(f, "{}:{:02}", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn broken_fields_do_not_shift_selection_or_wrap_ticks() {
        let row =
            parse_stat("2 (a)b) S 0 0 0 bad 0 0 0 0 0 0 18446744073709551615 8 0 0 0 0 0 0 12");
        assert_eq!(row.as_ref().map(|s| s.state), Some('S'));
        assert_eq!(
            row.map(|s| (s.tty_nr, s.ticks, s.start_ticks)),
            Some((0, u64::MAX, Some(12)))
        );
        assert_eq!(comm("2 (a)b) S"), Some("a)b"));
    }
}
