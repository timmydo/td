//! Bounded per-file line counts and Git-style totals for one page.
use super::*;
use std::time::{Duration, Instant};

// Past any page bound, no further file on the page is counted.
pub(super) const PAGE_FILES: usize = 1024;
pub(super) const PAGE_BYTES: usize = 32 << 20;
pub(super) const PAGE_CELLS: usize = 32 << 20;
pub(super) const PAGE_WORK: usize = 256 << 20;
pub(super) const PAGE_TIME: Duration = Duration::from_secs(2);
// A full diff shows changes under its own budget of the same bounds,
// with this long past the clock floor.
pub(super) const CHANGES_TIME: Duration = Duration::from_secs(10);
// The clock is consulted only once a page has admitted this many files
// or read this many blob bytes.
pub(super) const CLOCK_FILES: usize = 64;
pub(super) const CLOCK_BYTES: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stat {
    Lines { added: usize, removed: usize },
    Binary,
    Large,
    // Within the size limits, but a middle past the comparison bounds,
    // which a file page shows as one replacement.
    Replaced,
    Submodule,
    Uncounted,
}

#[derive(Clone, Copy)]
pub(super) struct PageBudget {
    files: usize,
    bytes: usize,
    cells: usize,
    work: usize,
    deadline: Instant,
    closed: bool,
}

impl PageBudget {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            files: PAGE_FILES,
            bytes: PAGE_BYTES,
            cells: PAGE_CELLS,
            work: PAGE_WORK,
            deadline,
            closed: false,
        }
    }

    /// The budget for comparing what a full diff shows.
    pub(super) fn for_changes() -> Self {
        let now = Instant::now();
        Self::new(now.checked_add(CHANGES_TIME).unwrap_or(now))
    }

    pub(super) fn starting_now() -> Self {
        let now = Instant::now();
        Self::new(now.checked_add(PAGE_TIME).unwrap_or(now))
    }

    /// Admit one more file whose blobs need reading. The clock applies
    /// only past a floor of work, so a small page counts everything
    /// however loaded the host is.
    pub(super) fn open(&mut self) -> bool {
        let floor = PAGE_FILES - self.files < CLOCK_FILES && PAGE_BYTES - self.bytes < CLOCK_BYTES;
        if self.closed
            || self.files == 0
            || self.bytes == 0
            || (!floor && Instant::now() >= self.deadline)
        {
            self.closed = true;
            return false;
        }
        self.files -= 1;
        true
    }

    /// Charge blob bytes already read. The file that crosses the
    /// bound finishes; later files are not counted.
    pub(super) fn charge(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_sub(bytes);
    }

    /// Reserve comparison work before running it.
    pub(super) fn compare(&mut self, cells: usize, work: usize) -> bool {
        if self.closed || cells > self.cells || work > self.work {
            self.closed = true;
            return false;
        }
        self.cells -= cells;
        self.work -= work;
        true
    }

    pub(super) fn close(&mut self) {
        self.closed = true;
    }
}

#[derive(Default)]
pub(super) struct Totals {
    pub(super) files: usize,
    added: usize,
    removed: usize,
    excluded: usize,
}

impl Totals {
    pub(super) fn add(&mut self, stat: Stat) {
        self.files += 1;
        match stat {
            Stat::Lines { added, removed } => {
                self.added = self.added.saturating_add(added);
                self.removed = self.removed.saturating_add(removed);
            }
            Stat::Large | Stat::Replaced | Stat::Uncounted => self.excluded += 1,
            Stat::Binary | Stat::Submodule => (),
        }
    }

    /// Git's --stat summary. Zero insertions or deletions are omitted
    /// unless both are zero.
    pub(super) fn show(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        let plural = |n| if n == 1 { "" } else { "s" };
        let (files, added, removed) = (self.files, self.added, self.removed);
        page.markup(format_args!(
            r#"<p class="total">{files} file{} changed"#,
            plural(files)
        ))?;
        if added != 0 || removed == 0 {
            page.markup(format_args!(", {added} insertion{}(+)", plural(added)))?;
        }
        if removed != 0 || added == 0 {
            page.markup(format_args!(", {removed} deletion{}(−)", plural(removed)))?;
        }
        if self.excluded != 0 {
            page.markup(format_args!(
                " · lines not counted for {} file{}",
                self.excluded,
                plural(self.excluded)
            ))?;
        }
        page.text("</p>")
    }
}

/// The summary badge: a status word where it applies, then the stat.
pub(super) fn badge(page: &mut Page<'_, impl Reservations>, status: &str, stat: Stat) -> Render {
    page.text(r#"<span class="stat">"#)?;
    page.text(match status {
        "Added" => "added ",
        "Deleted" => "deleted ",
        "Renamed" => "renamed ",
        "Type changed" => "type changed ",
        _ => "",
    })?;
    match stat {
        Stat::Lines { added, removed } => page.markup(format_args!(
            r#"<b class="add">+{added}</b> <b class="del">−{removed}</b>"#
        ))?,
        Stat::Binary => page.text("binary")?,
        Stat::Large | Stat::Replaced => page.text("large")?,
        Stat::Submodule => page.text("submodule")?,
        Stat::Uncounted => page.text("not counted")?,
    }
    page.text("</span>")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn html(run: impl FnOnce(&mut Page<'_, Alloc>) -> Render) -> String {
        let admission = Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        run(&mut page).unwrap();
        String::from_utf8(page.body).unwrap()
    }

    fn total(stats: &[Stat]) -> String {
        let mut totals = Totals::default();
        for stat in stats {
            totals.add(*stat);
        }
        html(|page| totals.show(page))
    }

    #[test]
    fn totals_follow_git_stat_wording() {
        let lines = |added, removed| Stat::Lines { added, removed };
        for (stats, text) in [
            (
                &[lines(1, 0)][..],
                "1 file changed, 1 insertion(+)</p>",
            ),
            (&[lines(0, 2)], "1 file changed, 2 deletions(−)</p>"),
            (
                &[lines(0, 0)],
                "1 file changed, 0 insertions(+), 0 deletions(−)</p>",
            ),
            (
                &[lines(12, 3), Stat::Binary, lines(0, 1), Stat::Submodule],
                "4 files changed, 12 insertions(+), 4 deletions(−)</p>",
            ),
            (
                &[lines(2, 1), Stat::Large, Stat::Uncounted],
                "3 files changed, 2 insertions(+), 1 deletion(−) · lines not counted for 2 files</p>",
            ),
        ] {
            assert!(total(stats).ends_with(text), "{}", total(stats));
        }
    }

    #[test]
    fn badges_name_the_status_then_the_stat() {
        let lines = Stat::Lines {
            added: 12,
            removed: 3,
        };
        let badge = |status, stat| html(|page| badge(page, status, stat));
        assert!(badge("Modified", lines).contains(r#"">+12</b> <b class="del">−3</b>"#));
        assert!(!badge("Modified", lines).contains("modified"));
        assert!(badge("Added", Stat::Binary).ends_with(">added binary</span>"));
        assert!(badge("Deleted", lines).contains(">deleted <b"));
        assert!(badge("Renamed", lines).contains(">renamed <b"));
        assert!(badge("Modified", Stat::Large).ends_with(">large</span>"));
        assert!(badge("Modified", Stat::Uncounted).ends_with(">not counted</span>"));
        assert!(badge("Added", Stat::Submodule).ends_with(">added submodule</span>"));
    }

    #[test]
    fn page_budget_closes_on_the_first_exhausted_bound() {
        let later = Instant::now() + Duration::from_secs(60);
        let mut files = PageBudget::new(later);
        for _ in 0..PAGE_FILES {
            assert!(files.open());
        }
        assert!(!files.open());
        assert!(!files.compare(0, 0));

        let mut bytes = PageBudget::new(later);
        assert!(bytes.open());
        bytes.charge(PAGE_BYTES + 1);
        assert!(!bytes.open());

        let mut cells = PageBudget::new(later);
        assert!(cells.compare(PAGE_CELLS - 1, 0));
        assert!(!cells.compare(2, 0));
        assert!(!cells.open() && !cells.compare(0, 0));

        let mut work = PageBudget::new(later);
        assert!(work.compare(0, PAGE_WORK));
        assert!(!work.compare(0, 1));

        // A past deadline stops admission only past the floor of work.
        let mut late = PageBudget::new(Instant::now());
        for _ in 0..CLOCK_FILES {
            assert!(late.open());
        }
        assert!(!late.open());
        let mut late = PageBudget::new(Instant::now());
        assert!(late.open());
        late.charge(CLOCK_BYTES - 1);
        assert!(late.open());
        late.charge(1);
        assert!(!late.open());

        let mut closed = PageBudget::new(later);
        closed.close();
        assert!(!closed.open());
    }
}
