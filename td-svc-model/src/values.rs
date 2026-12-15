//! Service table scalar values and bounds.
use core::{fmt, time::Duration};

/// Where a unit's processes are accounted.
///
/// A unit that hands its process to another cgroup cannot be bounded by one of
/// its own, and the table is where a reader looks to find out which is which —
/// so it is declared rather than guessed from the `exec=` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Cgroup {
    /// Its own leaf under `/sys/fs/cgroup/system`, created before it starts.
    #[default]
    Service,
    /// The uid-1000 session leaf. `td-login` joins it before dropping
    /// privilege, so the process leaves any leaf td-svc might have made — which
    /// is why declaring this refuses limits rather than writing inert ones.
    Session,
}

/// What a requested stop ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stop {
    /// The unit's containment: TERM, then KILL at `stop-timeout`.
    #[default]
    Group,
    /// The containment as for `Group`, then the whole service leaf through
    /// its `cgroup.kill` at the KILL deadline; the stop finishes only once
    /// `cgroup.events` reads `populated 0`. Reaches descendants that left the
    /// process group, such as sessions that `setsid()`.
    Leaf,
}

/// The controls written into a unit's leaf before it starts.
///
/// `None` is "unbounded", not "default": cgroup v2's own default is `max`, and
/// writing a number nobody chose is how a service acquires a limit its author
/// never reasoned about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Limits {
    /// `memory.max`, in bytes.
    pub memory_max: Option<u64>,
    /// `pids.max`.
    pub pids_max: Option<u64>,
    /// `cpu.weight`, 1..=10000. A share under contention, never a ceiling.
    pub cpu_weight: Option<u32>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        self.memory_max.is_none() && self.pids_max.is_none() && self.cpu_weight.is_none()
    }
}

/// The longest name cgroupfs will accept as a directory, so the longest a unit
/// may be named. Exceeding it fails with `ENAMETOOLONG` at boot; refused at
/// `check` time instead.
pub const MAX_LEAF_NAME: usize = 255;

/// One path component: not empty, not `.` or `..`, and no separator.
pub fn is_safe_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Every oneshot gets a deadline whether or not it declares one.
///
/// Without a default, a oneshot that HANGS never settles, and everything
/// ordered after it waits forever — the console included. That is I5's worst
/// outcome reached at runtime, from a table `check` passes as clean, with none
/// of the three console defences engaged: they all reason about the graph, and
/// this is a stall.
pub const DEFAULT_ONESHOT_TIMEOUT: Duration = Duration::from_secs(90);

pub fn name_syntax(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invalid<'a> {
    Seconds(&'a str),
    Duration(u64),
    Bytes(&'a str),
    ZeroBytes(&'a str),
    Overflow(&'a str),
    Count(&'a str),
    ZeroCount(&'a str),
    Weight(&'a str),
    BadWeight(&'a str),
    Bool(&'a str),
}
impl fmt::Display for Invalid<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Seconds(value) => write!(f, "'{value}' is not a whole number of seconds"),
            Self::Duration(seconds) => write!(
                f,
                "{seconds}s exceeds the {MAX_DURATION_SECS}s ceiling for a supervision deadline"
            ),
            Self::Bytes(value) => write!(f, "expected a byte count like 64M, got '{value}'"),
            Self::ZeroBytes(value) => write!(
                f,
                "'{value}' is zero; omit the key for unbounded rather than writing a \
             limit no process can start under"
            ),
            Self::Overflow(value) => write!(f, "'{value}' overflows a byte count"),
            Self::Count(value) => write!(f, "expected a count, got '{value}'"),
            Self::ZeroCount(value) => write!(
                f,
                "'{value}' is zero; a unit that may hold no process cannot start"
            ),
            Self::Weight(value) => write!(f, "expected a cpu weight, got '{value}'"),
            Self::BadWeight(value) => write!(f, "cpu weight '{value}' is outside 1..=10000"),
            Self::Bool(other) => write!(f, "expected yes or no, got '{other}'"),
        }
    }
}
/// An hour. Every duration this table carries is a supervision deadline, and a
/// deadline longer than this is a mistake — but more concretely, an unbounded
/// one reaches `Instant + Duration`, which PANICS on overflow, and `panic=abort`
/// makes that the end of the supervisor.
const MAX_DURATION_SECS: u64 = 3600;

pub fn parse_duration(value: &str) -> Result<Duration, Invalid<'_>> {
    let seconds: u64 = value.parse().map_err(|_| Invalid::Seconds(value))?;
    if seconds > MAX_DURATION_SECS {
        return Err(Invalid::Duration(seconds));
    }
    Ok(Duration::from_secs(seconds))
}

/// A byte count with an optional `K`, `M` or `G` suffix, all binary.
///
/// No `max`: leaving the key out is how a unit says unbounded, and a second
/// spelling for it would be a value that reads as a limit and is not one. No
/// bare `0` either — `memory.max=0` kills the service on its first page, which
/// is never what a table meant to say.
pub fn parse_bytes(value: &str) -> Result<u64, Invalid<'_>> {
    // `strip_suffix` rather than `&value[..value.len() - 1]`: the slice is
    // provably in bounds and on a char boundary here, but it is still the
    // panicking construct AGENTS.md refuses, and this says the same thing.
    let (digits, scale) = match value.strip_suffix('K') {
        Some(digits) => (digits, 1024u64),
        None => match value.strip_suffix('M') {
            Some(digits) => (digits, 1024 * 1024),
            None => match value.strip_suffix('G') {
                Some(digits) => (digits, 1024 * 1024 * 1024),
                None => (value, 1),
            },
        },
    };
    let number: u64 = digits.parse().map_err(|_| Invalid::Bytes(value))?;
    if number == 0 {
        return Err(Invalid::ZeroBytes(value));
    }
    number.checked_mul(scale).ok_or(Invalid::Overflow(value))
}

/// A positive count. Zero is refused for the same reason a zero byte limit is.
pub fn parse_count(value: &str) -> Result<u64, Invalid<'_>> {
    let number: u64 = value.parse().map_err(|_| Invalid::Count(value))?;
    if number == 0 {
        return Err(Invalid::ZeroCount(value));
    }
    Ok(number)
}

/// `cpu.weight` takes 1..=10000 and the kernel refuses anything else, so this
/// refuses it here, where the diagnostic can name the unit and the table line.
pub fn parse_weight(value: &str) -> Result<u32, Invalid<'_>> {
    let number: u32 = value.parse().map_err(|_| Invalid::Weight(value))?;
    if !(1..=10_000).contains(&number) {
        return Err(Invalid::BadWeight(value));
    }
    Ok(number)
}

/// `yes`/`no`, and nothing else.
///
/// No `true`/`1`/`on` synonyms: every spelling admitted is a spelling the next
/// reader has to know, and a rejected value says what it wanted.
pub fn parse_bool(value: &str) -> Result<bool, Invalid<'_>> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        other => Err(Invalid::Bool(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundaries_and_diagnostics() {
        assert_eq!(parse_duration("3600"), Ok(Duration::from_secs(3600)));
        assert_eq!(parse_duration("03601"), Err(Invalid::Duration(3601)));
        assert_eq!(
            parse_bytes("17179869184G"),
            Err(Invalid::Overflow("17179869184G"))
        );
        assert_eq!(
            parse_bool("true").unwrap_err().to_string(),
            "expected yes or no, got 'true'"
        );
        assert!(name_syntax("test_1-a"));
        for bad in ["", "a/b", "a.b", "é"] {
            assert!(!name_syntax(bad));
        }
    }
    #[test]
    fn a_size_is_binary_and_never_zero() {
        for (text, want) in [
            ("512", 512u64),
            ("1K", 1024),
            ("2M", 2 << 20),
            ("1G", 1 << 30),
        ] {
            assert_eq!(parse_bytes(text), Ok(want), "{text}");
        }
        for bad in [
            "0",
            "0M",
            "",
            "M",
            "-1",
            "64MB",
            "1.5M",
            "99999999999999999999G",
        ] {
            assert!(parse_bytes(bad).is_err(), "{bad} was accepted");
        }
        assert!(
            parse_count("0").is_err(),
            "a unit may not hold zero processes"
        );
        assert_eq!(parse_count("32"), Ok(32));
        for bad in ["0", "10001", "-1", "x"] {
            assert!(parse_weight(bad).is_err(), "cpu weight {bad} was accepted");
        }
        assert_eq!(parse_weight("1"), Ok(1));
        assert_eq!(parse_weight("10000"), Ok(10_000));
    }
}
