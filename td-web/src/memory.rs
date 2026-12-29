//! Page admission follows owners, including workers and replaced outputs.
//! A page's terms are td-page's (`td_page::memory`); the root holds them
//! and their control blocks.
use td_alloc::{Budget, BudgetError};

pub(crate) use td_page::memory::{PAGES, PICTURES};
pub(crate) const PICTURE_WORK: usize = 200 << 20;

const PAGE_ROOT_BYTES: usize = PAGES + 16 * Budget::metadata_bytes();

pub(crate) fn root(attempts: usize) -> Result<Budget, BudgetError> {
    Budget::with_reservation_limit(PAGE_ROOT_BYTES, attempts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_page::memory::{FONTS, PAGE, SHEETS};
    /// DESIGN.md §10, "The jail": what td-alloc holds (the root, `PAGES`
    /// and its control blocks) and the fixed terms beside it stay at least
    /// 20 MB under the jail's `memory-high`.
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn the_page_budgets_fit_the_jail() {
        // The window at 3840x2160, §3's measured 144 MB rounded up, and the
        // jail's memory-high and pids-max are copied by hand and reviewed.
        const WINDOW: usize = 145_000_000;
        const MEMORY_HIGH: usize = 1504 << 20;
        const SITE_COUNT: usize = crate::sites::SITES;
        const CHILD: usize = crate::sites::SITE_BYTES + (32 << 20);
        const CHANNEL: usize = crate::realms::TRANSPORT;
        use crate::app::SAVE_STACK;
        // The subresource bodies in flight, before the render thread
        // decodes them: a sheet's at most 1 MiB, a picture's at
        // most MAX_SUBRESOURCE, held in reserve before it exists.
        const MAX_SUBRESOURCE: usize = 4 << 20;
        assert!(td_page::gather::MAX_SHEET <= MAX_SUBRESOURCE);
        // A font's body too, which shares the subresources' slots.
        assert!(crate::fonts::MAX_FONT_BODY as usize <= MAX_SUBRESOURCE);
        // One picture at a time is a large one.
        let large = crate::pictures::MAX_LARGE_PICTURE as usize - MAX_SUBRESOURCE;
        let subresources = crate::subresource::MAX_SUBRESOURCES * MAX_SUBRESOURCE + large;
        // Socket bodies stay in the page's script child budget. Count
        // four worker stacks plus URL and service setup separately.
        use crate::subresource::socket;
        let sockets = socket::LIMIT * (socket::STACK + (64 << 10));
        assert_eq!(sockets, 1280 << 10);
        // A blocked helper can outlive its requesting script slot.
        const DIALS: usize = crate::subresource::SCRIPT_SLOTS;
        assert!(DIALS <= td_fs::UNIX_CONNECTORS);
        let connectors = DIALS * (td_fs::UNIX_CONNECT_STACK_BYTES + (64 << 10));
        assert_eq!(connectors, 1280 << 10);
        // td-page holds a page's terms to their sum and the tree and
        // sheets to their terms.
        assert_eq!(PAGE + SHEETS + PICTURES + FONTS, PAGES);
        // A navigated picture's peak, its decoders' bulk and the table
        // overhead, fits the root.
        assert!(PICTURE_WORK >= td_ui::picture::MAX_PICTURE_PIXELS * 12);
        assert!(PICTURE_WORK <= PAGES);
        let root = root(usize::MAX).unwrap();
        assert_eq!(root.limit(), PAGES + 16 * Budget::metadata_bytes());
        let bodies = crate::app::MAX_WORKERS * crate::fetch::MAX_DOCUMENT as usize;
        // A save holds a frame at a time, whatever its file's size.
        let saves = crate::app::MAX_SAVES * (SAVE_STACK + (128 << 10));
        // Every fetch that sends cookies holds a header from their term.
        assert!(
            crate::app::MAX_WORKERS + crate::app::MAX_SAVES + crate::subresource::MAX_SUBRESOURCES
                <= crate::cookies::FETCHES
        );
        // Two jars while the window is private: its own, kept aside, and
        // the private one (DESIGN.md §6, "Private windows").
        let cookies = 2 * (crate::cookies::TERM + crate::cookies::HEADERS);
        // The profile's td-kv tables, outside td-alloc (DESIGN.md §6, "The
        // profile"): its entries' bytes and, each, its key's and value's
        // allocations and its map slot, reckoned at 128 bytes; twice, as a
        // commit copies the tables a reader still holds; and the one
        // record replaying or writing holds whole, at most the file.
        const ROW_MEMORY: usize = 128;
        let profile = 2 * (crate::profile::BUDGET + crate::profile::MAX_ROWS * ROW_MEMORY)
            + crate::profile::MAX_FILE as usize;
        // The bookmarks' and the cookies' own stores, likewise but for the
        // record of an import's commit, whose buffer grows to twice the table's
        // bytes, and of a replay, at most the file: for their moment those
        // stand in the margin below and in what is above `MEMORY_HIGH`.
        let own: usize = [&crate::profile::OWN_BOOKMARKS, &crate::profile::OWN_COOKIES]
            .into_iter()
            .map(|table| 2 * (table.bytes + table.rows * ROW_MEMORY))
            .sum();
        let total = WINDOW
            + td_ui::prose::ATLAS
            + bodies
            + saves
            + cookies
            + profile
            + own
            + crate::origins::MEMORY
            + crate::origins::STACK
            + subresources
            + sockets
            + connectors
            + td_layout::WORKING_BYTES
            // The filter lists' index and the text it reads ("Blocking").
            + crate::blocking::MEMORY
            + root.limit();
        assert!(total + 20_000_000 <= 768 << 20, "{total}");
        let all = total + SITE_COUNT * CHILD + CHANNEL + td_ui::window::MIXED_FRAME_BYTES;
        assert!(all + 20_000_000 <= MEMORY_HIGH, "{all}");
        const PIDS_MAX: usize = 54;
        // The writer of sites' files and the one that hands over a session's
        // link with them. The Firefox worker and packaged client run
        // concurrently. Their memory is reserved in the page root.
        let tasks = 8
            + 2
            + crate::app::MAX_WORKERS
            + crate::app::MAX_SAVES
            + crate::subresource::MAX_SUBRESOURCES
            + socket::LIMIT
            + DIALS
            + SITE_COUNT * 2;
        assert!(tasks + 12 <= PIDS_MAX);
    }
}
