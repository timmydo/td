//! Key-list navigation in response to explicit chords and wheel travel.

/// The chord that shows the key list, and hides it again.
pub const CHORD: &str = "F1";

/// What a chord did to the open list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    /// The list closed.
    Closed,
    /// The list scrolled.
    Moved,
    /// Nothing moved: not one of the list's keys, or one held at an end.
    /// The list keeps it from the program all the same while it is open.
    Kept,
}

/// Whether the list is shown, and its first shown line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Help {
    open: bool,
    first: usize,
}

impl Help {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Shows the list from its top.
    pub fn open(&mut self) {
        *self = Self {
            open: true,
            first: 0,
        };
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn first(&self) -> usize {
        self.first
    }

    /// A chord while the list is open over `total` lines, `page` of them
    /// shown: `Escape`, `q`, `?` and `CHORD` close it; `j`, `Down`, `k`,
    /// `Up`, `PageDown`, `" "`, `PageUp`, `Home`, `g`, `End` and `G`
    /// scroll it, stopping where the last line is on the last row.
    pub fn key(&mut self, chord: &str, total: usize, page: usize) -> Step {
        let page = page.max(1);
        let last = total.saturating_sub(page);
        let first = match chord {
            "Escape" | "q" | "?" | CHORD => {
                self.open = false;
                return Step::Closed;
            }
            "j" | "Down" => self.first.saturating_add(1),
            "k" | "Up" => self.first.saturating_sub(1),
            // The keymap spells an unmodified space as itself.
            "PageDown" | " " => self.first.saturating_add(page),
            "PageUp" => self.first.saturating_sub(page),
            "Home" | "g" => 0,
            "End" | "G" => last,
            _ => return Step::Kept,
        };
        let first = first.min(last);
        if first == self.first {
            // A held key at an end stops repeating and paints nothing.
            return Step::Kept;
        }
        self.first = first;
        Step::Moved
    }

    /// Holds the first line where the last line is on the last row, as
    /// the surface or the lines change under it.
    pub fn clamp(&mut self, total: usize, page: usize) {
        self.first = self.first.min(total.saturating_sub(page.max(1)));
    }

    /// Wheel travel of `rows` lines, down when positive.
    pub fn wheel(&mut self, rows: isize, total: usize, page: usize) {
        let last = total.saturating_sub(page.max(1));
        let travel = rows.unsigned_abs();
        self.first = if rows < 0 {
            self.first.saturating_sub(travel)
        } else {
            self.first.saturating_add(travel)
        }
        .min(last);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_travel_and_resizing_keep_the_first_line_in_range() {
        let mut help = Help::default();
        help.open();
        assert_eq!(help.key("End", usize::MAX, 0), Step::Moved);
        assert_eq!(help.first(), usize::MAX - 1);
        help.wheel(isize::MAX, usize::MAX, 0);
        assert_eq!(help.first(), usize::MAX - 1);
        assert_eq!(help.key("PageDown", usize::MAX, 0), Step::Kept);
        help.clamp(9, 2);
        assert_eq!(help.first(), 7);
        help.wheel(isize::MIN, 9, 2);
        assert_eq!(help.first(), 0);
        assert_eq!(help.key("Down", 0, usize::MAX), Step::Kept);
        assert!(help.is_open());
    }
}
