//! File age, byte counts and permission predicates for find, plus test expressions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmp {
    Less,
    Exactly,
    More,
}

impl Cmp {
    pub fn holds(self, have: u64, want: u64) -> bool {
        match self {
            Cmp::Less => have < want,
            Cmp::Exactly => have == want,
            Cmp::More => have > want,
        }
    }
}

#[derive(Debug)]
pub enum Perm {
    Exact(u32),
    All(u32),
    Any(u32),
}

/// `+N`, `-N` or `N`.
pub fn numeric(spec: &str) -> Result<(Cmp, u64), Option<core::num::ParseIntError>> {
    let (cmp, digits) = match spec.as_bytes().first() {
        Some(b'+') => (Cmp::More, spec.get(1..).unwrap_or("")),
        Some(b'-') => (Cmp::Less, spec.get(1..).unwrap_or("")),
        _ => (Cmp::Exactly, spec),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(None);
    }
    digits.parse().map(|n| (cmp, n)).map_err(Some)
}

pub fn size_unit(spec: &str) -> (&str, u64) {
    const UNITS: &[(char, u64)] = &[
        ('c', 1),
        ('w', 2),
        ('b', 512),
        ('k', 1024),
        ('M', 1024 * 1024),
        ('G', 1024 * 1024 * 1024),
    ];
    UNITS
        .iter()
        .find_map(|(suffix, unit)| spec.strip_suffix(*suffix).map(|n| (n, *unit)))
        .unwrap_or((spec, 512))
}

impl Perm {
    pub fn parse(spec: &str) -> Option<Self> {
        let (kind, digits) = match spec.as_bytes().first() {
            Some(b'-') => ('-', spec.get(1..).unwrap_or("")),
            Some(b'/') => ('/', spec.get(1..).unwrap_or("")),
            _ => ('=', spec),
        };
        let mode = u32::from_str_radix(digits, 8)
            .ok()
            .filter(|m| *m <= 0o7777)?;
        Some(match kind {
            '-' => Perm::All(mode),
            '/' => Perm::Any(mode),
            _ => Perm::Exact(mode),
        })
    }

    pub fn holds(&self, permissions: u32) -> bool {
        let mode = permissions & 0o7777;
        match self {
            Perm::Exact(m) => mode == *m,
            Perm::All(m) => mode & m == *m,
            Perm::Any(m) => *m == 0 || mode & m != 0,
        }
    }
}
impl Cmp {
    /// The exact minute interval excludes the lower boundary.
    pub fn minutes(self, age: i128, n: u64) -> bool {
        let unit = 60_000_000_000i128;
        let n = i128::from(n);
        match self {
            Cmp::Less => age < n * unit,
            Cmp::More => age > n * unit,
            Cmp::Exactly => age > (n - 1) * unit && age <= n * unit,
        }
    }
}

/// The boot script scan reads the permitted operators from the applet.
pub struct Operators<'a> {
    pub unary: &'a [&'a str],
    pub binary: &'a [&'a str],
    pub refused: &'a [&'a str],
}

#[derive(Debug, Eq, PartialEq)]
pub enum TestError<'a> {
    Expression,
    Unknown(&'a str),
    Refused(&'a str),
    Integer(&'a str),
}

impl Operators<'_> {
    /// POSIX test uses argument count first. A binary comparison wins
    /// over a leading bang when the left operand itself is "!".
    pub fn evaluate<'a>(
        &self,
        argv: &[&'a str],
        file: impl FnOnce(&str, &str) -> Option<bool>,
    ) -> Result<bool, TestError<'a>> {
        let unary = |op: &'a str, arg: &str| {
            if self.refused.contains(&op) {
                return Err(TestError::Refused(op));
            }
            if !self.unary.contains(&op) {
                return Err(TestError::Unknown(op));
            }
            match op {
                "-n" => Ok(!arg.is_empty()),
                "-z" => Ok(arg.is_empty()),
                _ => file(op, arg).ok_or(TestError::Unknown(op)),
            }
        };
        match argv {
            [] => Ok(false),
            [a] => Ok(!a.is_empty()),
            ["!", a] => Ok(a.is_empty()),
            [op, a] => unary(op, a),
            [a, op, b] if self.binary.contains(op) => binary(a, op, b),
            ["!", op, a] => unary(op, a).map(|answer| !answer),
            ["!", a, op, b] if self.binary.contains(op) => binary(a, op, b).map(|answer| !answer),
            _ => Err(TestError::Expression),
        }
    }
}

fn binary<'a>(a: &'a str, op: &'a str, b: &'a str) -> Result<bool, TestError<'a>> {
    if op == "=" {
        return Ok(a == b);
    }
    if op == "!=" {
        return Ok(a != b);
    }
    // Both dash and busybox accept surrounding blanks.
    let number = |s: &'a str| s.trim().parse::<i64>().map_err(|_| TestError::Integer(s));
    let (x, y) = (number(a)?, number(b)?);
    Ok(match op {
        "-eq" => x == y,
        "-ne" => x != y,
        "-lt" => x < y,
        "-le" => x <= y,
        "-gt" => x > y,
        "-ge" => x >= y,
        _ => return Err(TestError::Unknown(op)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comparisons_and_errors_precede_negation() {
        let ops = Operators {
            unary: &["-f", "-n"],
            binary: &["=", "-gt"],
            refused: &["-r"],
        };
        let eval = |args| ops.evaluate(args, |op, arg| Some(op == "-f" && arg == "file"));
        assert_eq!(eval(&["!", "=", "!"]), Ok(true));
        assert_eq!(eval(&["!", "-f", "file"]), Ok(false));
        assert_eq!(eval(&["!", "-r", "file"]), Err(TestError::Refused("-r")));
        assert_eq!(eval(&["!", "x", "-gt", "1"]), Err(TestError::Integer("x")));
        assert_eq!(eval(&[" 2 ", "-gt", "1"]), Ok(true));
        assert_eq!(eval(&["-n"]), Ok(true));
    }
    #[test]
    fn minute_boundaries_include_future_files() {
        let minute = 60_000_000_000;
        assert!(Cmp::Exactly.minutes(-1, 0));
        assert!(!Cmp::Exactly.minutes(0, 1));
        assert!(Cmp::Exactly.minutes(minute, 1));
        assert!(Cmp::More.minutes(minute + 1, 1));
    }
    #[test]
    fn mode_and_units_follow_the_primaries() {
        assert!(Perm::parse("/0").is_some_and(|m| m.holds(0)));
        assert!(Perm::parse("-0644").is_some_and(|m| m.holds(0o100755)));
        assert!(Perm::parse("10000").is_none());
        assert_eq!(size_unit("+1M"), ("+1", 1048576));
        assert_eq!(size_unit("7"), ("7", 512));
    }
}
