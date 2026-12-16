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

use crate::allocation::{self, Reservations};
use td_std::string::String;
use td_std::vec::Vec;

#[derive(Debug, PartialEq, Eq)]
pub enum Field {
    Pid,
    Tty,
    Stat,
    Time,
    Cmd,
    Start,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Column<'a> {
    pub field: Field,
    pub header: &'a str,
}

#[derive(Default)]
pub struct Options<'a> {
    pub pids: Vec<u64>,
    pub all: bool,
    pub columns: Vec<Column<'a>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OptionError<'a> {
    Missing(&'a str),
    Pid(&'a str),
    Empty,
    Field(&'a str),
    Flag(&'a str),
    Memory,
}
impl<'a> Options<'a> {
    pub fn selects(&self, pid: u64) -> bool {
        self.all || self.pids.is_empty() || self.pids.contains(&pid)
    }
    /// Append one invocation, restoring the previous selection on error.
    pub fn parse(
        &mut self,
        admission: &impl Reservations,
        args: impl Iterator<Item = &'a str>,
    ) -> Result<(), OptionError<'a>> {
        let before = (self.pids.len(), self.columns.len(), self.all);
        let result = parse(admission, self, args);
        if result.is_err() {
            self.pids.truncate(before.0);
            self.columns.truncate(before.1);
            self.all = before.2;
        }
        result
    }
}
fn parse<'a>(
    admission: &impl Reservations,
    options: &mut Options<'a>,
    mut args: impl Iterator<Item = &'a str>,
) -> Result<(), OptionError<'a>> {
    while let Some(arg) = args.next() {
        if arg == "-p" || arg == "-o" {
            let value = args.next().ok_or(OptionError::Missing(arg))?;
            if arg == "-p" {
                for part in value.split(',').flat_map(str::split_whitespace) {
                    let pid = part
                        .parse::<u32>()
                        .ok()
                        .filter(|p| *p > 0 && *p <= i32::MAX as u32)
                        .ok_or(OptionError::Pid(part))?;
                    allocation::push_in(admission, &mut options.pids, u64::from(pid))
                        .map_err(|_| OptionError::Memory)?;
                }
                if value.trim().is_empty() || value.split(',').any(|v| v.trim().is_empty()) {
                    return Err(OptionError::Empty);
                }
            } else {
                for part in value.split(',') {
                    let (name, custom) = match part.split_once('=') {
                        Some((name, header)) => (name, Some(header)),
                        None => (part, None),
                    };
                    let (field, header) = match name {
                        "pid" => (Field::Pid, "PID"),
                        "tty" => (Field::Tty, "TTY"),
                        "stat" => (Field::Stat, "STAT"),
                        "time" => (Field::Time, "TIME"),
                        "cmd" => (Field::Cmd, "CMD"),
                        "lstart" => (Field::Start, "STARTED"),
                        _ => return Err(OptionError::Field(name)),
                    };
                    allocation::push_in(
                        admission,
                        &mut options.columns,
                        Column {
                            field,
                            header: custom.unwrap_or(header),
                        },
                    )
                    .map_err(|_| OptionError::Memory)?;
                }
            }
        } else if accept_flags(arg) {
            options.all |= arg.chars().any(|c| "eAax".contains(c));
        } else {
            return Err(OptionError::Flag(arg));
        }
    }
    Ok(())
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

pub struct Proc {
    pub pid: u64,
    pub tty: String,
    pub state: char,
    pub ticks: u64,
    pub start_ticks: Option<u64>,
    pub cmd: String,
}

/// A missing process selects the heading. The host resolves local time.
pub struct Line<'a> {
    pub columns: &'a [Column<'a>],
    pub process: Option<&'a Proc>,
    pub started: &'a str,
}
fn row(
    f: &mut fmt::Formatter<'_>,
    pid: impl fmt::Display,
    tty: &str,
    state: impl fmt::Display,
    time: &str,
    cmd: &str,
) -> fmt::Result {
    writeln!(f, "{pid:>5} {tty:<8} {state:<4} {time:>8} {cmd}")
}
impl fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.columns.is_empty() {
            let Some(p) = self.process else {
                return row(f, "PID", "TTY", "STAT", "TIME", "CMD");
            };
            let mut buf = [0; 32];
            let time = allocation::format_into(&mut buf, format_args!("{}", CpuTime(p.ticks)))?;
            return row(f, p.pid, &p.tty, p.state, time, &p.cmd);
        }
        if self.process.is_none() && self.columns.iter().all(|c| c.header.is_empty()) {
            return Ok(());
        }
        for (i, col) in self.columns.iter().enumerate() {
            if i != 0 {
                f.write_str(" ")?;
            }
            let Some(p) = self.process else {
                f.write_str(col.header)?;
                continue;
            };
            match col.field {
                Field::Pid => write!(f, "{}", p.pid)?,
                Field::Tty => f.write_str(&p.tty)?,
                Field::Stat => write!(f, "{}", p.state)?,
                Field::Time => write!(f, "{}", CpuTime(p.ticks))?,
                Field::Cmd => f.write_str(&p.cmd)?,
                Field::Start => f.write_str(self.started)?,
            }
        }
        f.write_str("\n")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn header_and_rows_share_column_widths() {
        let p = Proc {
            pid: 1,
            tty: "?".into(),
            state: 'S',
            ticks: 100,
            start_ticks: None,
            cmd: "[init]".into(),
        };
        let render = |process| {
            Line {
                columns: &[],
                process,
                started: "",
            }
            .to_string()
        };
        let header = render(None);
        let line = render(Some(&p));
        assert_eq!(header.len() - "CMD\n".len(), line.len() - "[init]\n".len());
        assert!(header.starts_with("  PID TTY      STAT"));
        assert_eq!(line, "    1 ?        S        0:01 [init]\n");
        let columns = [
            Column {
                field: Field::Cmd,
                header: "",
            },
            Column {
                field: Field::Time,
                header: "",
            },
        ];
        assert_eq!(
            Line {
                columns: &columns,
                process: None,
                started: ""
            }
            .to_string(),
            ""
        );
        assert_eq!(
            Line {
                columns: &columns,
                process: Some(&p),
                started: ""
            }
            .to_string(),
            "[init] 0:01\n"
        );
    }
    #[test]
    fn selections_restore_both_destinations_on_failure() {
        let run = |a: &allocation::Alloc| {
            let mut out = Options::default();
            let r = out.parse(a, ["-A", "-p", "7,8", "-o", "pid=,stat"].into_iter());
            if r.is_err() {
                assert!(out.pids.is_empty() && out.columns.is_empty() && !out.all);
            } else {
                assert!(out.selects(9));
                assert_eq!(out.pids, [7, 8]);
                assert_eq!(out.columns.first().map(|c| c.header), Some(""));
            }
            r
        };
        assert_eq!(run(&allocation::Alloc::new(0)), Err(OptionError::Memory));
        assert_eq!(run(&allocation::Alloc::new(1)), Err(OptionError::Memory));
        assert_eq!(run(&allocation::Alloc::new(2)), Ok(()));
        let a = allocation::Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(()));
        let mut out = Options::default();
        assert_eq!(out.parse(&a, ["-p", "1"].into_iter()), Ok(()));
        assert_eq!(
            out.parse(&a, ["-A", "-o", "pid", "-p", "2,"].into_iter()),
            Err(OptionError::Empty)
        );
        assert_eq!(out.pids, [1]);
        assert!(out.columns.is_empty() && !out.selects(2));
    }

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
