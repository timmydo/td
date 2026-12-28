//! Bounded per-file line counts and Git-style totals for one page.
use super::*;
use std::time::{Duration, Instant};

// Past any page bound, no further file on the page is counted.
pub(super) const PAGE_FILES: usize = 1024;
pub(super) const PAGE_BYTES: usize = 32 << 20;
/// Steps of td-git's line comparison one file may take, which every page
/// that shows the file gives it, so that all show the same lines, and those
/// one page's files take before no other is compared.
pub(super) const FILE_STEPS: usize = 128 << 20;
pub(super) const PAGE_STEPS: usize = 128 << 20;
pub(super) const PAGE_TIME: Duration = Duration::from_secs(2);
// The clock is consulted only once a page has admitted this many files
// or read this many blob bytes.
pub(super) const CLOCK_FILES: usize = 64;
pub(super) const CLOCK_BYTES: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stat {
    Lines { added: usize, removed: usize },
    Opaque(lines::Opaque),
    // Past what the repository reader does for one request.
    Unread,
    Submodule,
    Uncounted,
}

#[derive(Clone, Copy)]
pub(super) struct PageBudget {
    files: usize,
    bytes: usize,
    steps: usize,
    deadline: Instant,
    closed: bool,
}

impl PageBudget {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            files: PAGE_FILES,
            bytes: PAGE_BYTES,
            steps: PAGE_STEPS,
            deadline,
            closed: false,
        }
    }

    pub(super) fn starting_now() -> Self {
        let now = Instant::now();
        Self::new(now.checked_add(PAGE_TIME).unwrap_or(now))
    }

    /// Whether nothing was asked of it yet.
    pub(super) fn untouched(&self) -> bool {
        !self.closed && (self.files, self.bytes, self.steps) == (PAGE_FILES, PAGE_BYTES, PAGE_STEPS)
    }

    /// Admit one more file whose blobs need reading. The clock applies
    /// only past a floor of work, so a small page counts everything
    /// however loaded the host is.
    pub(super) fn open(&mut self) -> bool {
        let floor = PAGE_FILES - self.files < CLOCK_FILES && PAGE_BYTES - self.bytes < CLOCK_BYTES;
        if self.closed
            || self.files == 0
            || self.bytes == 0
            || self.steps == 0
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

    /// Run one file's comparison, unless the page has spent its steps. The
    /// file that crosses the bound finishes, as with bytes.
    pub(super) fn compare<T>(
        &mut self,
        run: impl FnOnce(&mut usize) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        if self.closed || self.steps == 0 {
            self.closed = true;
            return Ok(None);
        }
        let mut left = FILE_STEPS;
        let done = run(&mut left)?;
        self.steps = self.steps.saturating_sub(FILE_STEPS - left);
        Ok(Some(done))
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
            Stat::Unread | Stat::Uncounted => self.excluded += 1,
            Stat::Opaque(_) | Stat::Submodule => (),
        }
    }

    /// Whether every file's lines were counted.
    pub(super) fn complete(&self) -> bool {
        self.excluded == 0
    }

    /// As a note keeps them.
    pub(super) fn record<'b>(&self, buf: &'b mut [u8; 96]) -> Result<&'b [u8], Failure> {
        let line = format_args!(
            "{} {} {} {}\n",
            self.files, self.added, self.removed, self.excluded
        );
        Ok(format_into(buf, line).map_err(|_| invalid())?.as_bytes())
    }

    /// What `record` wrote, or None for anything else.
    pub(super) fn parse(text: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(text).ok()?.strip_suffix('\n')?;
        let mut numbers = text.split(' ').map(|n| n.parse().ok());
        let mut next = || numbers.next().flatten();
        let totals = Self {
            files: next()?,
            added: next()?,
            removed: next()?,
            excluded: next()?,
        };
        numbers.next().is_none().then_some(totals)
    }

    /// The lines alone, after the number of files.
    pub(super) fn brief(&self, page: &mut Page<'_, impl Reservations>) -> Render {
        page.markup(format_args!(
            r#" <span class="stat"><b class="add">+{}</b> <b class="del">−{}</b></span>"#,
            self.added, self.removed
        ))?;
        match self.excluded {
            0 => Ok(()),
            1 => page.text(", lines not counted for 1 file"),
            n => page.markup(format_args!(", lines not counted for {n} files")),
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
        Stat::Opaque(opaque) => page.text(opaque.name())?,
        Stat::Unread => page.text("not read")?,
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

    fn binary() -> Stat {
        Stat::Opaque(lines::pair(b"\0", b"").unwrap_err())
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
                &[lines(12, 3), binary(), lines(0, 1), Stat::Submodule],
                "4 files changed, 12 insertions(+), 4 deletions(−)</p>",
            ),
            (
                &[lines(2, 1), Stat::Unread, Stat::Uncounted],
                "3 files changed, 2 insertions(+), 1 deletion(−) · lines not counted for 2 files</p>",
            ),
        ] {
            assert!(total(stats).ends_with(text), "{}", total(stats));
        }
    }

    #[test]
    fn totals_are_kept_and_told_in_brief() {
        let mut totals = Totals::default();
        let lines = Stat::Lines {
            added: 12,
            removed: 3,
        };
        totals.add(lines);
        assert!(totals.complete());
        let brief = |totals: &Totals| html(|page| totals.brief(page));
        let plain = r#" <span class="stat"><b class="add">+12</b> <b class="del">−3</b></span>"#;
        assert_eq!(brief(&totals), plain);
        totals.add(Stat::Uncounted);
        assert!(!totals.complete());
        let cut = format!("{plain}, lines not counted for 1 file");
        assert_eq!(brief(&totals), cut);
        let mut buf = [0; 96];
        let kept = totals.record(&mut buf).ok().unwrap();
        assert_eq!(kept, b"2 12 3 1\n");
        let read = Totals::parse(kept).unwrap();
        assert_eq!((read.files, brief(&read)), (2, cut));
        // One that was cut short or holds something else is counted again.
        for text in ["", "2 12 3 1", "2 12 3\n", "2 12 3 1 0\n", "2 12 x 1\n"] {
            assert!(Totals::parse(text.as_bytes()).is_none(), "{text:?}");
        }
        let mut longest = [0; 96];
        let most = Totals {
            files: usize::MAX,
            added: usize::MAX,
            removed: usize::MAX,
            excluded: usize::MAX,
        };
        assert!(most.record(&mut longest).is_ok());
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
        assert!(badge("Added", binary()).ends_with(">added binary</span>"));
        assert!(badge("Deleted", lines).contains(">deleted <b"));
        assert!(badge("Renamed", lines).contains(">renamed <b"));
        assert!(badge("Modified", Stat::Unread).ends_with(">not read</span>"));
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
        assert_eq!(files.compare(|_| Ok(())), Ok(None));

        let mut bytes = PageBudget::new(later);
        assert!(bytes.open());
        bytes.charge(PAGE_BYTES + 1);
        assert!(!bytes.open());

        // The file that crosses the bound finishes; the next is not run.
        let mut steps = PageBudget::new(later);
        let take = |budget: &mut PageBudget, n: usize| {
            budget
                .compare(|left| {
                    assert_eq!(*left, FILE_STEPS);
                    *left -= n;
                    Ok(n)
                })
                .unwrap()
        };
        assert_eq!(take(&mut steps, PAGE_STEPS - 1), Some(PAGE_STEPS - 1));
        assert_eq!(take(&mut steps, FILE_STEPS), Some(FILE_STEPS));
        // No other is opened, though none asked to be compared yet.
        let mut next = steps;
        assert!(!next.open());
        assert_eq!(take(&mut steps, 0), None);
        assert!(!steps.open());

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
