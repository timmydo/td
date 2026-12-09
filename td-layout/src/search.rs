//! Incremental search over displayed scalars and their source positions.
use td_alloc::{Budget, BudgetError, BudgetVec};
use td_font::prose::shown;

/// The maximum number of query scalars used for matching.
pub const MAX_QUERY: usize = 256;

/// One scalar folded for matching: a tab as a space, another control as
/// U+FFFD, then its lowercase when that is one scalar.
fn fold(c: char) -> char {
    let c = shown(c);
    let mut lower = char::to_lowercase(c);
    match (lower.next(), lower.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

/// Knuth–Morris–Pratt search with non-overlapping matches.
pub struct Matcher<P> {
    needle: BudgetVec<char>,
    borders: BudgetVec<usize>,
    starts: BudgetVec<P>,
    matched: usize,
    next: usize,
}

impl<P: Copy + Default> Matcher<P> {
    /// Compile a query in caller-owned scratch. An empty query takes no storage.
    pub fn new(query: &str, memory: &Budget) -> Result<Option<Self>, BudgetError> {
        let count = query.chars().take(MAX_QUERY).count();
        if count == 0 {
            return Ok(None);
        }
        let mut needle = td_alloc::BudgetVec::with_capacity(memory, count)?;
        for c in query.chars().take(MAX_QUERY) {
            needle.try_push(fold(c))?;
        }
        // Knuth, Morris and Pratt's failure function.
        let mut borders = BudgetVec::filled(memory, count, 0usize)?;
        let mut k = 0usize;
        for i in 1..count {
            let c = needle.get(i).copied();
            while k > 0 && needle.get(k).copied() != c {
                k = borders.get(k - 1).copied().unwrap_or(0);
            }
            if needle.get(k).copied() == c {
                k += 1;
            }
            if let Some(slot) = borders.get_mut(i) {
                *slot = k;
            }
        }
        // Where each of the last `count` scalars started, by position mod count.
        let starts = BudgetVec::filled(memory, count, P::default())?;
        Ok(Some(Self {
            needle,
            borders,
            starts,
            matched: 0,
            next: 0,
        }))
    }

    /// End a contiguous run so no match spans the boundary.
    pub fn boundary(&mut self) {
        self.matched = 0;
    }

    /// Consume one scalar and return its match's first position on completion.
    pub fn feed(&mut self, scalar: char, start: P) -> Option<P> {
        let c = fold(scalar);
        *self.starts.get_mut(self.next)? = start;
        self.next = (self.next + 1) % self.needle.len();
        while self.matched > 0 && self.needle.get(self.matched) != Some(&c) {
            self.matched = self.borders.get(self.matched - 1).copied().unwrap_or(0);
        }
        if self.needle.get(self.matched) == Some(&c) {
            self.matched += 1;
        }
        if self.matched == self.needle.len() {
            self.matched = 0;
            return self.starts.get(self.next).copied();
        }
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_border_fallback_keeps_the_start_even_after_the_ring_wraps() {
        let budget = Budget::new(4096).unwrap();
        let mut matcher = Matcher::new("AAb", &budget).unwrap().unwrap();
        let hits: Vec<_> = "aaaaabAAb"
            .chars()
            .enumerate()
            .filter_map(|(pos, c)| matcher.feed(c, pos))
            .collect();
        assert_eq!(hits, [3, 6]);
        assert_eq!(matcher.feed('a', 9), None);
        matcher.boundary();
        assert_eq!(matcher.feed('a', 10), None);
        assert_eq!(matcher.feed('b', 11), None);
    }
}
