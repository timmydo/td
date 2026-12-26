//! A window's tabs (DESIGN.md, "Tabs"): their order, which is shown,
//! and the tabs closed that `Ctrl+Shift+T` opens again. The tab shown is
//! the window's own state; each other is parked as the caller's `T`. Its
//! storage is taken once, at its bounds, from the window's budget.

use td_alloc::{Budget, BudgetError, BudgetVec};

/// The most tabs a window holds, several times what a person keeps: a
/// parked tab is its addresses, with a page only while there is room, and
/// the window's budget refuses a tab it has none for.
pub const MAX_TABS: usize = 1000;
/// The most closed tabs kept to open again, the oldest let go first.
pub const MAX_CLOSED: usize = 16;

pub struct Tabs<T> {
    /// Each tab in order, `None` at the one shown.
    slots: BudgetVec<Option<T>>,
    active: usize,
    /// The pinned prefix, with no ordinary tab among the pins.
    pins: usize,
    /// The tabs opened behind the one shown since it was shown, which lie
    /// after it in order, so the next opened goes after them.
    opened: usize,
    /// Tabs closed, the last closed last, each with the place it had.
    closed: BudgetVec<(usize, bool, T)>,
}

impl<T> Tabs<T> {
    /// One tab, shown.
    pub fn new(budget: &Budget) -> Result<Self, BudgetError> {
        let mut slots = td_alloc::BudgetVec::with_capacity(budget, MAX_TABS)?;
        slots
            .push_within_capacity(None)
            .map_err(|_| BudgetError::Limit)?;
        Ok(Self {
            slots,
            active: 0,
            pins: 0,
            opened: 0,
            closed: td_alloc::BudgetVec::with_capacity(budget, MAX_CLOSED)?,
        })
    }

    /// Build separately from the starting tab so one damaged row or a
    /// refusal leaves the window untouched. The initial vacancy stands in
    /// for the active tab, or for an explicit launch address at the end.
    pub fn from_session(
        budget: &Budget,
        entries: impl Iterator<Item = Option<(T, bool, bool)>>,
    ) -> Option<(Self, Option<T>)> {
        let mut tabs = Self::new(budget).ok()?;
        let mut shown = None;
        let mut active = None;
        let mut ordinary = false;
        for entry in entries {
            let (tab, pin, live) = entry?;
            if pin && ordinary {
                return None;
            }
            ordinary |= !pin;
            if live {
                if shown.is_some() {
                    return None;
                }
                active = Some(tabs.len() - 1);
                shown = Some(tab);
            } else if tabs.room() {
                tabs.slots.push_within_capacity(Some(tab)).ok()?;
            } else {
                // All saved places plus an explicit launch address.
                break;
            }
            tabs.pins += usize::from(pin);
        }
        tabs.place(0, active.unwrap_or(tabs.len() - 1));
        Some((tabs, shown))
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The place of the tab shown, from 0.
    pub fn active(&self) -> usize {
        self.active
    }

    pub fn pinned(&self, at: usize) -> bool {
        at < self.pins
    }

    /// Move without losing a parked page or changing which tab is shown.
    fn place(&mut self, from: usize, to: usize) {
        if let Some(range) = self.slots.get_mut(from.min(to)..=from.max(to)) {
            if from < to {
                range.rotate_left(1);
            } else {
                range.rotate_right(1);
            }
            if let Some(active) = self.slots.iter().position(Option::is_none) {
                self.active = active;
            }
            self.opened = 0;
        }
    }

    pub fn toggle_pin(&mut self) {
        if self.pinned(self.active) {
            self.pins -= 1;
            self.place(self.active, self.pins);
        } else {
            self.place(self.active, self.pins);
            self.pins += 1;
        }
    }

    pub fn reorder(&mut self, from: usize, to: usize) {
        if from != to && self.pinned(from) == self.pinned(to) {
            self.place(from, to);
        }
    }

    /// Tab `at`: its parked state, none for the one shown.
    pub fn get(&self, at: usize) -> Option<Option<&T>> {
        self.slots.get(at).map(Option::as_ref)
    }

    /// Each tab in order: its parked state, none for the one shown.
    pub fn iter(&self) -> impl Iterator<Item = Option<&T>> {
        self.slots.iter().map(Option::as_ref)
    }

    /// Each tab parked, in order, then each closed tab kept, the last
    /// closed last.
    pub fn parked_mut(&mut self) -> impl Iterator<Item = &mut T> {
        let closed = self.closed.iter_mut().map(|(_, _, tab)| tab);
        self.slots.iter_mut().flatten().chain(closed)
    }

    /// Each closed tab kept, the last closed last.
    pub fn closed_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.closed.iter_mut().map(|(_, _, tab)| tab)
    }

    /// Whether another tab fits.
    pub fn room(&self) -> bool {
        self.len() < MAX_TABS && self.len() < self.slots.capacity()
    }

    /// Whether `Ctrl+Shift+T` has a tab to open again, and room for it.
    pub fn can_reopen(&self) -> bool {
        !self.closed.is_empty() && self.room()
    }

    /// `tab` placed at `at`, or last; where it was placed. The caller has
    /// looked for room, and places it after the tab shown or makes it the
    /// tab shown.
    fn put(&mut self, at: usize, tab: Option<T>) -> usize {
        let at = at.min(self.len());
        if self.slots.push_within_capacity(tab).is_err() {
            return at;
        }
        if let Some(moved) = self.slots.get_mut(at..) {
            moved.rotate_right(1);
        }
        at
    }

    /// Where a tab opened from the one shown goes: after it and the tabs
    /// opened from it since it was shown.
    fn beside(&self) -> usize {
        (self.active + 1).max(self.pins) + self.opened
    }

    /// `tab` opened behind the one shown, after it and the tabs opened
    /// from it since it was shown; refused, and given back, past
    /// `MAX_TABS`.
    pub fn open_behind(&mut self, tab: T) -> Result<(), T> {
        if !self.room() {
            return Err(tab);
        }
        self.put(self.beside(), Some(tab));
        self.opened += 1;
        Ok(())
    }

    /// A tab opened and shown, `shown` the state of the one shown before,
    /// parked in its place: last, or (`beside`) after the one shown and
    /// those opened from it. Refused past `MAX_TABS`, `shown` given back.
    pub fn open_shown(&mut self, beside: bool, shown: T) -> Result<(), T> {
        if !self.room() {
            return Err(shown);
        }
        let at = if beside { self.beside() } else { self.len() };
        self.park(shown);
        self.active = self.put(at, None);
        self.opened = 0;
        Ok(())
    }

    /// Tab `to` shown, `shown` the state of the one shown, parked in its
    /// place; the state of `to` given back. Refused, `shown` given back,
    /// when `to` is the tab shown or no tab.
    pub fn show(&mut self, to: usize, shown: T) -> Result<T, T> {
        if to == self.active {
            return Err(shown);
        }
        let Some(target) = self.slots.get_mut(to).and_then(Option::take) else {
            return Err(shown);
        };
        self.park(shown);
        self.active = to;
        self.opened = 0;
        Ok(target)
    }

    /// The tab shown closed, `kept` its state to open again, if any; the
    /// state of the tab shown next, the one after it, else the one
    /// before. None, and nothing closed, when it is the only tab.
    pub fn close(&mut self, kept: Option<T>) -> Option<T> {
        if self.len() <= 1 {
            return None;
        }
        let at = self.active;
        self.slots.remove(at);
        let pinned = self.pinned(at);
        self.pins -= usize::from(pinned);
        self.active = at.min(self.len() - 1);
        self.opened = 0;
        let next = self.slots.get_mut(self.active).and_then(Option::take);
        if let Some(kept) = kept {
            self.keep_closed(at, pinned, kept);
        }
        next
    }

    /// Tab `at`, not the one shown, closed and kept to open again.
    /// False, and nothing closed, for the tab shown or no tab.
    pub fn close_behind(&mut self, at: usize) -> bool {
        if at == self.active || at >= self.len() {
            return false;
        }
        let Some(Some(tab)) = self.slots.remove(at) else {
            return false;
        };
        if at < self.active {
            self.active -= 1;
        } else if at >= self.pins && at < self.beside() {
            self.opened = self.opened.saturating_sub(1);
        }
        let pinned = self.pinned(at);
        self.pins -= usize::from(pinned);
        self.keep_closed(at, pinned, tab);
        true
    }

    fn keep_closed(&mut self, at: usize, pinned: bool, tab: T) {
        if self.closed.len() >= MAX_CLOSED {
            self.closed.remove(0);
        }
        // Within the capacity taken at the start, made room for above.
        let _ = self.closed.push_within_capacity((at, pinned, tab));
    }

    /// The last tab closed, opened again at the place it had and shown,
    /// `shown` the state of the one shown, parked in its place; the state
    /// of the one opened given back. Refused, `shown` given back, with
    /// none closed or past `MAX_TABS`.
    pub fn reopen(&mut self, shown: T) -> Result<T, T> {
        if !self.room() {
            return Err(shown);
        }
        let Some((at, pinned, tab)) = self.closed.pop() else {
            return Err(shown);
        };
        self.park(shown);
        let place = if pinned {
            at.min(self.pins)
        } else {
            at.max(self.pins)
        };
        self.active = self.put(place, None);
        self.pins += usize::from(pinned);
        self.opened = 0;
        Ok(tab)
    }

    /// Every tab but the one shown, and every tab closed, handed to
    /// `let_go`: the tab shown is then the only one, and none opens again.
    pub fn close_others(&mut self, mut let_go: impl FnMut(T)) {
        while self.len() > self.active + 1 {
            if let Some(Some(tab)) = self.slots.pop() {
                let_go(tab);
            }
        }
        for _ in 0..self.active {
            if let Some(Some(tab)) = self.slots.remove(0) {
                let_go(tab);
            }
        }
        while let Some((_, _, tab)) = self.closed.pop() {
            let_go(tab);
        }
        self.pins = 0;
        self.active = 0;
        self.opened = 0;
    }

    /// `shown` parked in the place of the tab shown.
    fn park(&mut self, shown: T) {
        if let Some(slot) = self.slots.get_mut(self.active) {
            *slot = Some(shown);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn pins_stay_together_across_open_close_and_reorder() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        tabs.toggle_pin();
        assert_eq!(tabs.show(2, 10), Ok(2));
        tabs.toggle_pin();
        assert_eq!(order(&tabs), [10, 0, 1]);
        assert_eq!(tabs.show(0, 20), Ok(10));
        tabs.open_behind(3).unwrap();
        tabs.open_behind(4).unwrap();
        assert_eq!(order(&tabs), [0, 20, 3, 4, 1]);
        assert!(tabs.close_behind(1));
        tabs.open_behind(5).unwrap();
        assert_eq!(order(&tabs), [0, 3, 4, 5, 1]);
        tabs.reorder(2, 0);
        tabs.reorder(1, 3);
        assert_eq!(order(&tabs), [0, 4, 5, 3, 1]);
        tabs.toggle_pin();
        assert_eq!(tabs.reopen(10), Ok(20));
        assert_eq!(order(&tabs), [0, 10, 4, 5, 3, 1]);
        assert!(tabs.pinned(0));
        assert!(!tabs.pinned(1));
    }

    /// Each tab's parked state in order, `0` for the one shown.
    fn order(tabs: &Tabs<u32>) -> std::vec::Vec<u32> {
        tabs.iter().map(|tab| tab.copied().unwrap_or(0)).collect()
    }

    fn budget() -> Budget {
        Budget::new(1 << 20).unwrap()
    }

    #[test]
    fn tabs_opened_behind_follow_the_one_shown_in_order() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        assert_eq!(order(&tabs), [0, 1, 2]);
        assert_eq!(tabs.active(), 0);
        // Shown, it opens its own after it, before the next tab.
        assert_eq!(tabs.show(1, 10), Ok(1));
        tabs.open_behind(3).unwrap();
        assert_eq!(order(&tabs), [10, 0, 3, 2]);
        assert_eq!(tabs.active(), 1);
    }

    #[test]
    fn a_tab_opened_shown_parks_the_one_shown() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_shown(false, 10).unwrap();
        assert_eq!(order(&tabs), [10, 1, 0]);
        assert_eq!(tabs.active(), 2);
        assert_eq!(tabs.show(0, 20), Ok(10));
        tabs.open_shown(true, 30).unwrap();
        assert_eq!(order(&tabs), [30, 0, 1, 20]);
        assert_eq!(tabs.active(), 1);
    }

    #[test]
    fn showing_the_tab_shown_or_none_is_refused() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        assert_eq!(tabs.show(0, 10), Err(10));
        assert_eq!(tabs.show(2, 10), Err(10));
        assert_eq!(order(&tabs), [0, 1]);
    }

    #[test]
    fn past_the_bound_no_tab_opens() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        for n in 1..MAX_TABS {
            tabs.open_behind(n as u32).unwrap();
        }
        assert_eq!(tabs.len(), MAX_TABS);
        assert_eq!(tabs.open_behind(99), Err(99));
        assert_eq!(tabs.open_shown(true, 99), Err(99));
        assert_eq!(tabs.len(), MAX_TABS);
        assert_eq!(tabs.active(), 0);
    }

    #[test]
    fn closing_shows_the_next_tab_else_the_one_before_and_keeps_it() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        assert_eq!(tabs.show(1, 10), Ok(1));
        // [10, shown, 2]: the one after is shown next.
        assert_eq!(tabs.close(Some(11)), Some(2));
        assert_eq!(order(&tabs), [10, 0]);
        assert_eq!(tabs.active(), 1);
        // The last: the one before.
        assert_eq!(tabs.close(Some(12)), Some(10));
        assert_eq!(order(&tabs), [0]);
        // The only tab is not closed.
        assert_eq!(tabs.close(Some(13)), None);
        assert_eq!(tabs.len(), 1);
        // Opened again in the order closed, last first, at its place.
        assert_eq!(tabs.reopen(20), Ok(12));
        assert_eq!(order(&tabs), [20, 0]);
        assert_eq!(tabs.reopen(21), Ok(11));
        assert_eq!(order(&tabs), [20, 0, 21]);
        assert_eq!(tabs.active(), 1);
        assert!(!tabs.can_reopen());
        assert_eq!(tabs.reopen(22), Err(22));
    }

    #[test]
    fn a_tab_behind_closes_and_the_one_shown_stays() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        assert_eq!(tabs.show(2, 10), Ok(2));
        assert!(tabs.close_behind(0));
        assert_eq!(order(&tabs), [1, 0]);
        assert_eq!(tabs.active(), 1);
        assert!(!tabs.close_behind(1), "the tab shown");
        assert!(!tabs.close_behind(5), "no tab");
        assert_eq!(tabs.reopen(20), Ok(10));
        assert_eq!(order(&tabs), [0, 1, 20]);
        assert_eq!(tabs.active(), 0);
    }

    #[test]
    fn closing_a_tab_opened_behind_places_the_next_one_after_the_rest() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(9).unwrap();
        // Shown and left: no tab is opened from the first now.
        assert_eq!(tabs.show(1, 10), Ok(9));
        assert_eq!(tabs.show(0, 9), Ok(10));
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        assert_eq!(order(&tabs), [0, 1, 2, 9]);
        assert!(tabs.close_behind(1));
        tabs.open_behind(3).unwrap();
        assert_eq!(order(&tabs), [0, 2, 3, 9]);
    }

    #[test]
    fn the_closed_tabs_kept_are_the_last_closed() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        for n in 1..=(MAX_CLOSED as u32 + 2) {
            tabs.open_behind(n).unwrap();
            assert!(tabs.close_behind(1));
        }
        let mut opened = std::vec::Vec::new();
        let mut shown = 100;
        while let Ok(tab) = tabs.reopen(shown) {
            opened.push(tab);
            shown += 1;
        }
        let last: std::vec::Vec<u32> = (3..=(MAX_CLOSED as u32 + 2)).rev().collect();
        assert_eq!(opened, last);
    }

    #[test]
    fn closing_the_others_leaves_the_one_shown_alone() {
        let mut tabs = Tabs::new(&budget()).unwrap();
        tabs.open_behind(1).unwrap();
        tabs.open_behind(2).unwrap();
        tabs.open_behind(3).unwrap();
        assert!(tabs.close_behind(3));
        assert_eq!(tabs.show(1, 10), Ok(1));
        tabs.open_behind(4).unwrap();
        // [10, shown, 4, 2], 3 closed.
        let mut gone = std::vec::Vec::new();
        tabs.close_others(|tab| gone.push(tab));
        gone.sort_unstable();
        assert_eq!(gone, [2, 3, 4, 10]);
        assert_eq!(order(&tabs), [0]);
        assert_eq!(tabs.active(), 0);
        assert!(!tabs.can_reopen());
        assert_eq!(tabs.reopen(20), Err(20));
        // The next opened behind goes after the one shown.
        tabs.open_behind(5).unwrap();
        tabs.open_behind(6).unwrap();
        assert_eq!(order(&tabs), [0, 5, 6]);
    }

    #[test]
    fn the_tabs_storage_is_the_budgets() {
        let budget = budget();
        let before = budget.used();
        let tabs = Tabs::<u64>::new(&budget).unwrap();
        let slots = MAX_TABS * std::mem::size_of::<Option<u64>>();
        let closed = MAX_CLOSED * std::mem::size_of::<(usize, bool, u64)>();
        assert_eq!(budget.used(), before + slots + closed);
        drop(tabs);
        assert_eq!(budget.used(), before);
        let small = Budget::new(Budget::metadata_bytes() + 16).unwrap();
        assert!(Tabs::<u64>::new(&small).is_err());
    }
}
