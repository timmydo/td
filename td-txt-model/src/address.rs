//! Sed address selection and per-command range state.
use td_std::prelude::*;

#[derive(Debug, Clone, Copy)]
pub enum Condition {
    Always,
    Substituted,
    Unchanged,
}

#[derive(Debug)]
enum Target {
    Name(Vec<u8>),
    At(Option<usize>),
}

#[derive(Debug)]
pub struct Branch {
    condition: Condition,
    target: Target,
}
impl Branch {
    pub fn new(condition: Condition, name: Vec<u8>) -> Self {
        Self {
            condition,
            target: Target::Name(name),
        }
    }

    pub fn resolve<E>(&mut self, lookup: impl FnOnce(&[u8]) -> Result<usize, E>) -> Result<(), E> {
        if let Target::Name(name) = &mut self.target {
            let at = if name.is_empty() {
                None
            } else {
                Some(lookup(name)?)
            };
            self.target = Target::At(at);
        }
        Ok(())
    }

    /// Conditional jumps consume the substitution flag on either outcome.
    /// A taken branch without a label completes the script.
    pub fn advance(&self, replaced: &mut bool, fallthrough: usize) -> Result<Option<usize>, &[u8]> {
        let at = match &self.target {
            Target::At(at) => *at,
            Target::Name(name) => return Err(name),
        };
        let take = match self.condition {
            Condition::Always => true,
            Condition::Substituted => core::mem::take(replaced),
            Condition::Unchanged => !core::mem::take(replaced),
        };
        Ok(if take { at } else { Some(fallthrough) })
    }
}

/// Consume the entire token even when a NUL shortens the label GNU uses.
pub fn parse_label<'a>(src: &'a [u8], pos: &mut usize) -> &'a [u8] {
    while matches!(src.get(*pos), Some(b' ' | b'\t')) {
        *pos += 1;
    }
    let start = *pos;
    while !matches!(
        src.get(*pos),
        None | Some(b'\n' | b' ' | b'\t' | b';' | b'}' | b'#')
    ) {
        *pos += 1;
    }
    src.get(start..*pos)
        .unwrap_or_default()
        .split(|b| *b == 0)
        .next()
        .unwrap_or_default()
}

pub fn parse_number(src: &[u8], pos: &mut usize) -> Option<u64> {
    let start = *pos;
    let mut n: u64 = 0;
    while let Some(b) = src.get(*pos).copied() {
        if !b.is_ascii_digit() {
            break;
        }
        // GNU's `in_integer` accumulates into a `countT` and lets it WRAP, so
        // a number past 2^64 is its remainder and not a clamp: `2^64+1` is
        // line 1 and `2^64` is line 0, which is then refused as an address.
        // Saturating instead was a silent wrong ANSWER -- the script ran,
        // matched nothing, and said nothing.
        n = n.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
        *pos += 1;
    }
    if *pos == start {
        return None;
    }
    Some(n)
}

#[derive(Debug)]
pub enum AddrKind {
    Line(u64),
    Last,
    /// Index into the script's regex table; `None` is the empty regex `//`.
    Rx(Option<usize>),
    Step {
        first: u64,
        step: u64,
    },
    /// `0` as the start of a range, so the end regex may match on line 1.
    Zero,
    /// What a `+`/`~` with a step of 0 leaves behind: an address that matches
    /// every line, which is how `sed -n '+p'` prints all of them.
    Always,
}

#[derive(Debug)]
pub enum Addr2 {
    Kind(AddrKind),
    Plus(u64),
    Multiple(u64),
}

#[derive(Debug, Default)]
pub struct Addr {
    pub a1: Option<AddrKind>,
    pub a2: Option<Addr2>,
    pub negate: bool,
}

impl Addr {
    pub fn is_range(&self) -> bool {
        self.a2.is_some()
    }
}

/// GNU's tri-state. `Closed` is not `Inactive`: a range whose start address is a
/// LINE NUMBER must not re-arm once it has closed, because `line >= start` would
/// otherwise be true forever after.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RangeState {
    #[default]
    Inactive,
    /// Running; carries the line the range started on, which is what `+N`/`~N`
    /// ends are measured from.
    Active(u64),
    Closed,
}

/// GNU's `addr,~N` end: the next multiple of N strictly greater than the start
/// (`line + N - line % N`), so `4,~2` runs through 6.
fn multiple_end(start: u64, n: u64) -> u64 {
    if n == 0 {
        return start;
    }
    // Saturating and wrapping cannot differ OBSERVABLY here, which is why `+N`'s
    // end moved to wrapping and this did not. Overflow needs `n` past the start
    // (or a start past 2^63, which no file reaches), and then `start % n` is
    // `start`, so the end is `n` wrapping and `u64::MAX - start` saturating --
    // both past any input. Changing it would be a rule no case could red.
    start.saturating_add(n).saturating_sub(start % n)
}

impl Addr {
    pub fn seed(&self) -> RangeState {
        if matches!(self.a1, Some(AddrKind::Zero)) && self.is_range() {
            RangeState::Active(0)
        } else {
            RangeState::Inactive
        }
    }

    /// Ask for EOF or a regex only when reached. Even an EOF probe can open a file.
    pub fn select<E>(
        &self,
        state: &mut RangeState,
        line: u64,
        mut probe: impl FnMut(Probe) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let mut matches = |addr: &AddrKind| match addr {
            AddrKind::Line(n) => Ok(line == *n),
            AddrKind::Zero => Ok(false),
            AddrKind::Always => Ok(true),
            AddrKind::Step { first, step } => {
                Ok(line >= *first && (line - *first).is_multiple_of(*step))
            }
            AddrKind::Last => probe(Probe::Last),
            AddrKind::Rx(slot) => probe(Probe::Regex(*slot)),
        };
        let Some(first) = &self.a1 else {
            return Ok(!self.negate);
        };
        let Some(end) = &self.a2 else {
            return Ok(matches(first)? != self.negate);
        };
        let (start, opening) = match *state {
            RangeState::Active(n) => (n, false),
            _ => {
                let starts = match first {
                    AddrKind::Line(n) => *state != RangeState::Closed && line >= *n,
                    _ => matches(first)?,
                };
                if !starts {
                    return Ok(self.negate);
                }
                (line, true)
            }
        };
        let (ends, selected) = match end {
            // A skipped numeric range closes without selecting. An exact start
            // still gets its first line even if the end precedes it.
            Addr2::Kind(AddrKind::Line(n)) => {
                let include_start = opening
                    && match first {
                        AddrKind::Line(a) => line == *a,
                        _ => true,
                    };
                (line >= *n, include_start || line <= *n)
            }
            // GNU postpones regex ends until the next cycle.
            Addr2::Kind(AddrKind::Rx(_) | AddrKind::Always | AddrKind::Zero) if opening => {
                (false, true)
            }
            Addr2::Kind(kind) => (matches(kind)?, true),
            // A wrapped +N end still allows a second line.
            Addr2::Plus(n) if opening => (*n == 0, true),
            Addr2::Plus(n) => (line >= start.wrapping_add(*n), true),
            Addr2::Multiple(n) => (line >= multiple_end(start, *n), true),
        };
        *state = if ends {
            RangeState::Closed
        } else {
            RangeState::Active(start)
        };
        Ok(selected != self.negate)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    Last,
    Regex(Option<usize>),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn branch_conditions_consume_the_flag_only_when_tested() {
        for (condition, hit, miss) in [
            (Condition::Always, 3, 3),
            (Condition::Substituted, 3, 1),
            (Condition::Unchanged, 1, 3),
        ] {
            let mut branch = Branch::new(condition, b"go".to_vec());
            assert_eq!(branch.resolve(|n| Err(n.to_vec())), Err(b"go".to_vec()));
            branch
                .resolve(|n| (n == b"go").then_some(3).ok_or(()))
                .unwrap();
            for (mut replaced, want) in [(true, hit), (false, miss)] {
                let keep = replaced && matches!(condition, Condition::Always);
                assert_eq!(branch.advance(&mut replaced, 1), Ok(Some(want)));
                assert_eq!(replaced, keep);
            }
        }
        let mut end = Branch::new(Condition::Always, Vec::new());
        end.resolve::<()>(|_| panic!("empty label")).unwrap();
        assert_eq!(end.advance(&mut false, 2), Ok(None));
    }

    #[test]
    fn script_tokens_wrap_counts_and_consume_hidden_label_suffixes() {
        let src = b"18446744073709551617 \tname\0extra;";
        let mut p = 0;
        assert_eq!(parse_number(src, &mut p), Some(1));
        assert_eq!(parse_label(src, &mut p), b"name");
        assert_eq!(p, src.len() - 1);
        assert_eq!(parse_number(src, &mut p), None);
        assert_eq!(p, src.len() - 1);
    }

    #[test]
    fn skipped_numeric_ranges_close_and_never_rearm() {
        let addr = Addr {
            a1: Some(AddrKind::Line(2)),
            a2: Some(Addr2::Kind(AddrKind::Line(1))),
            negate: false,
        };
        let mut state = addr.seed();
        for line in [3, 4] {
            assert_eq!(addr.select(&mut state, line, |_| Err(())), Ok(false));
            assert_eq!(state, RangeState::Closed);
        }
        assert_eq!(addr.select(&mut addr.seed(), 2, |_| Err(())), Ok(true));
    }
    #[test]
    fn regex_end_is_lazy_and_failure_preserves_range() {
        let mut addr = Addr {
            a1: Some(AddrKind::Line(1)),
            a2: Some(Addr2::Kind(AddrKind::Rx(None))),
            negate: false,
        };
        let mut state = addr.seed();
        assert_eq!(addr.select(&mut state, 1, |_| Err(())), Ok(true));
        assert_eq!(addr.select(&mut state, 2, |_| Err(())), Err(()));
        assert_eq!(state, RangeState::Active(1));
        addr.a1 = Some(AddrKind::Zero);
        let mut state = addr.seed();
        assert_eq!(
            addr.select(&mut state, 1, |p| Ok::<_, ()>(p == Probe::Regex(None))),
            Ok(true)
        );
        assert_eq!(state, RangeState::Closed);
    }
    #[test]
    fn wrapped_offsets_and_multiples_are_relative_to_the_start() {
        for (end, close) in [(Addr2::Plus(u64::MAX), 5), (Addr2::Multiple(2), 6)] {
            let addr = Addr {
                a1: Some(AddrKind::Line(4)),
                a2: Some(end),
                negate: true,
            };
            let mut state = addr.seed();
            for line in 4..=close {
                assert_eq!(addr.select(&mut state, line, |_| Err(())), Ok(false));
                assert_eq!(state == RangeState::Closed, line == close);
            }
        }
    }
}
