//! Sed address selection and per-command range state.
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
