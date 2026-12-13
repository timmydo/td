//! Pointer gestures over caller-supplied surface coordinates and time.

/// Pairs completed semantic clicks using caller-supplied monotonic time.
#[derive(Clone, Copy, Debug)]
pub struct DoubleClick<I> {
    previous: Option<(I, u64, i64, i64)>,
}
impl<I> Default for DoubleClick<I> {
    fn default() -> Self {
        Self { previous: None }
    }
}
impl<I: Copy + Eq> DoubleClick<I> {
    pub fn cancel(&mut self) {
        self.previous = None;
    }
    pub fn completed(&mut self, id: I, now_ns: u64, x: i64, y: i64) -> bool {
        let paired = self.previous.is_some_and(|(previous, at, px, py)| {
            previous == id
                && now_ns
                    .checked_sub(at)
                    .is_some_and(|elapsed| elapsed <= 500_000_000)
                && x.abs_diff(px) <= 4
                && y.abs_diff(py) <= 4
        });
        self.previous = if paired {
            None
        } else {
            Some((id, now_ns, x, y))
        };
        paired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_pair_limits_hold_near_the_clock_and_coordinate_bounds() {
        let mut clicks = DoubleClick::default();
        assert!(!clicks.completed(1, u64::MAX - 500_000_000, i64::MIN, i64::MAX));
        assert!(clicks.completed(1, u64::MAX, i64::MIN + 4, i64::MAX - 4));
        assert!(!clicks.completed(1, 0, 0, 0));
        assert!(!clicks.completed(1, 1, 5, 0));
        assert!(!clicks.completed(1, 2, 5, -5));
        assert!(clicks.completed(1, 3, 5, -5));
    }
}
