//! Bounded breadth-first discovery over caller-supplied directories.
use crate::allocation::{self, Reservations};
use td_std::vec::Vec;

/// Entry accounting spans all places. The caller can still probe an
/// exact directory after the first entry past the limit stopped listing.
pub struct Search<P> {
    remaining: Option<usize>,
    level: Vec<P>,
    next: Vec<P>,
}

impl<P: Ord> Search<P> {
    pub fn new(entries: usize) -> Self {
        Self {
            remaining: Some(entries),
            level: Vec::new(),
            next: Vec::new(),
        }
    }

    pub fn stopped(&self) -> bool {
        self.remaining.is_none()
    }

    /// Finish a whole level before testing the directories it yielded.
    /// Sort each parent's children separately, preserving parent order.
    /// Even an unreadable or hidden entry consumes one unit.
    pub fn find_in<I: Iterator>(
        &mut self,
        admission: &dyn Reservations,
        root: P,
        depth: usize,
        mut contains: impl FnMut(&P) -> Result<bool, allocation::Error>,
        mut list: impl FnMut(&P) -> Option<I>,
        mut directory: impl FnMut(I::Item) -> Result<Option<P>, allocation::Error>,
    ) -> Result<Option<P>, allocation::Error> {
        if contains(&root)? {
            return Ok(Some(root));
        }
        if depth == 0 || self.stopped() {
            return Ok(None);
        }
        self.level.clear();
        allocation::push_in(admission, &mut self.level, root)?;
        for _ in 0..depth {
            self.next.clear();
            for parent in &self.level {
                let Some(entries) = list(parent) else {
                    continue;
                };
                let begin = self.next.len();
                for entry in entries {
                    self.remaining = self.remaining.and_then(|n| n.checked_sub(1));
                    if self.stopped() {
                        return Ok(None);
                    }
                    if let Some(child) = directory(entry)? {
                        allocation::push_in(admission, &mut self.next, child)?;
                    }
                }
                if let Some(children) = self.next.get_mut(begin..) {
                    children.sort_unstable();
                }
            }
            if self.next.is_empty() {
                break;
            }
            for (index, path) in self.next.iter().enumerate() {
                if contains(path)? {
                    return Ok(self.next.drain(index..).next());
                }
            }
            core::mem::swap(&mut self.level, &mut self.next);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use allocation::{Alloc, Error};

    #[test]
    fn a_whole_level_is_sorted_per_parent_before_matching() -> Result<(), Error> {
        for order in [[2, 1], [1, 2]] {
            let mut search = Search::new(6);
            let found = search.find_in(
                &Alloc::new(8),
                0,
                2,
                |p| Ok(*p >= 3),
                |p| match p {
                    0 => Some(order.into_iter()),
                    1 => Some([6, 5].into_iter()),
                    2 => Some([4, 3].into_iter()),
                    _ => None,
                },
                |entry| Ok(Some(entry)),
            )?;
            assert_eq!(found, Some(5));
            assert!(!search.stopped());
        }
        Ok(())
    }

    #[test]
    fn excess_entries_discard_the_level_but_leave_exact_probes() -> Result<(), Error> {
        let mut search = Search::new(2);
        let mut inspected = 0;
        let found = search.find_in(
            &Alloc::new(2),
            0,
            1,
            |p| Ok(*p != 0),
            |_| Some([Some(1), None, Some(2)].into_iter()),
            |entry| {
                inspected += 1;
                Ok(entry)
            },
        )?;
        assert_eq!((found, inspected, search.stopped()), (None, 2, true));
        let none = Alloc::new(0);
        for root in [3, 4] {
            assert_eq!(
                search.find_in(
                    &none,
                    root,
                    1,
                    |p| Ok(*p == 4),
                    |_| {
                        inspected += 1;
                        Some(core::iter::empty())
                    },
                    |p| Ok(Some(p))
                )?,
                (root == 4).then_some(4)
            );
        }
        assert_eq!(inspected, 2);
        Ok(())
    }

    #[test]
    fn a_refused_level_never_returns_a_partial_match() -> Result<(), Error> {
        let walk = |admission: &Alloc, seen: &mut usize| {
            Search::new(128).find_in(
                admission,
                0,
                1,
                |p| Ok(*p == 1),
                |_| Some(1..=128),
                |p| {
                    *seen += 1;
                    Ok(Some(p))
                },
            )
        };
        let mut refused_after_first = false;
        for attempts in 0..=130 {
            let mut seen = 0;
            match walk(&Alloc::new(attempts), &mut seen) {
                Err(Error) => refused_after_first |= seen > 1,
                Ok(found) => {
                    assert!(refused_after_first);
                    assert_eq!((found, seen), (Some(1), 128));
                    let unlimited = Alloc::UNLIMITED;
                    assert_eq!(walk(&unlimited, &mut 0)?, found);
                    return Ok(());
                }
            }
        }
        Err(Error)
    }
}
