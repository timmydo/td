//! File age, byte counts and permission predicates for find, plus test expressions.
use crate::model_glob as glob;
use td_std::boxed::Box;
#[derive(Default, Clone, Copy, PartialEq)]
pub enum Follow {
    #[default]
    Never,
    Roots,
    All,
}

#[derive(Default)]
pub struct Traversal {
    pub follow: Follow,
    pub maxdepth: Option<usize>,
    pub mindepth: usize,
    pub depth_first: bool,
    pub xdev: bool,
}

pub struct Visit {
    pub before: bool,
    pub descend: bool,
    pub after: bool,
}

impl Traversal {
    pub fn follows(&self, depth: usize) -> bool {
        self.follow == Follow::All || (depth == 0 && self.follow == Follow::Roots)
    }
    pub fn visit(&self, depth: usize, directory: bool, dev: u64, root_dev: u64) -> Visit {
        let evaluate = depth >= self.mindepth;
        Visit {
            before: evaluate && !self.depth_first,
            after: evaluate && self.depth_first,
            descend: directory
                && self.maxdepth.is_none_or(|limit| depth < limit)
                && !(self.xdev && depth > 0 && dev != root_dev),
        }
    }
}

#[derive(Debug)]
pub enum Find<'a, T, A> {
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Not(Box<Self>),
    Const(bool),
    Name(&'a [u8], bool),
    Path(&'a [u8], bool),
    Type(u8),
    Newer(T),
    /// `-mtime`: whole days of age, rounded down.
    Age {
        cmp: Cmp,
        n: u64,
        unit_secs: u64,
    },
    /// `-mmin`: the exact age against N minutes, as GNU compares it: `N` is
    /// over N-1 and at most N, `+N` over N, `-N` under N.
    Minutes(Cmp, u64),
    Size {
        cmp: Cmp,
        n: u64,
        unit: u64,
    },
    Perm(Perm),
    Links(Cmp, u64),
    Action(A),
}

pub struct Facts<'a, T> {
    pub path: &'a [u8],
    pub kind: u8,
    pub modified: Option<T>,
    pub age_ns: i128,
    pub size: u64,
    pub mode: u32,
    pub links: u64,
}
impl<T: Ord, A> Find<'_, T, A> {
    /// None propagates a stopped walk through negation and either branch.
    pub fn evaluate(
        &self,
        e: &Facts<'_, T>,
        act: &mut impl FnMut(&A) -> Option<bool>,
    ) -> Option<bool> {
        Some(match self {
            Self::And(a, b) => a.evaluate(e, act)? && b.evaluate(e, act)?,
            Self::Or(a, b) => a.evaluate(e, act)? || b.evaluate(e, act)?,
            Self::Not(a) => !a.evaluate(e, act)?,
            Self::Const(v) => *v,
            Self::Name(pat, fold) => glob::matches(pat, base_name(e.path), *fold),
            Self::Path(pat, fold) => glob::matches(pat, e.path, *fold),
            Self::Type(t) => e.kind == *t,
            Self::Newer(t) => e.modified.as_ref().is_some_and(|m| m > t),
            Self::Minutes(cmp, n) => cmp.minutes(e.age_ns, *n),
            Self::Age { cmp, n, unit_secs } => {
                let age = u64::try_from(e.age_ns.max(0) / 1_000_000_000).unwrap_or(u64::MAX);
                cmp.holds(age.checked_div(*unit_secs)?, *n)
            }
            Self::Size { cmp, n, unit } => cmp.holds(
                e.size.div_ceil(core::num::NonZeroU64::new(*unit)?.get()),
                *n,
            ),
            Self::Perm(p) => p.holds(e.mode),
            Self::Links(cmp, n) => cmp.holds(e.links, *n),
            Self::Action(a) => return act(a),
        })
    }
}
/// The last component, ignoring trailing slashes (`find dir/ -name dir`).
fn base_name(mut b: &[u8]) -> &[u8] {
    while b.len() > 1 && b.last() == Some(&b'/') {
        b = b.get(..b.len() - 1).unwrap_or(b);
    }
    match b.iter().rposition(|&c| c == b'/') {
        Some(i) if b.len() > 1 => b.get(i + 1..).unwrap_or(b),
        _ => b,
    }
}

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
    #[test]
    fn boundaries_control_descent_independently_of_visit_order() {
        let mut walk = Traversal {
            follow: Follow::Roots,
            maxdepth: Some(2),
            mindepth: 1,
            depth_first: false,
            xdev: true,
        };
        assert!(walk.follows(0) && !walk.follows(1));
        let root = walk.visit(0, true, 7, 0);
        assert!(!root.before && !root.after && root.descend);
        let mount = walk.visit(1, true, 8, 7);
        assert!(mount.before && !mount.after && !mount.descend);
        walk.depth_first = true;
        let child = walk.visit(1, true, 7, 7);
        assert!(child.descend && child.after && !child.before);
        assert!(!walk.visit(2, true, 7, 7).descend);
        assert!(!walk.visit(1, false, 7, 7).descend);
    }
    #[test]
    fn stopped_and_skipped_actions_do_not_reach_the_next_branch() {
        use super::Find::*;
        let facts = Facts {
            path: b"a/b///",
            kind: b'f',
            modified: Some(0),
            age_ns: -1,
            size: 513,
            mode: 0o640,
            links: 2,
        };
        assert_eq!(base_name(facts.path), b"b");
        assert_eq!(base_name(b"/"), b"/");
        let mut calls = 0;
        let mut act = |_: &()| {
            calls += 1;
            None
        };
        let expr = Or(Box::new(Name(b"B", true)), Box::new(Action(())));
        assert_eq!(expr.evaluate(&facts, &mut act), Some(true));
        let expr = And(Box::new(Not(Box::new(Action(())))), Box::new(Action(())));
        assert_eq!(expr.evaluate(&facts, &mut act), None);
        assert_eq!(calls, 1);
        let size = Size {
            cmp: Cmp::Exactly,
            n: 2,
            unit: 512,
        };
        assert_eq!(size.evaluate(&facts, &mut |_: &()| None), Some(true));
    }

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
