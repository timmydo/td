//! Pages of td-web's own (DESIGN.md §6, "Pages of td-web's own"): lists
//! td-web writes as markup from its profile, the history's here, each
//! within `td_page::tree::MAX_OWN_MARKUP`, its text escaped, its links
//! absolute URLs the profile kept.

use core::fmt;

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};
use td_page::tree::MAX_OWN_MARKUP;

use crate::bookmarks;
use crate::profile::{self, Profile};

/// The room kept for what follows the last entry: the count of those
/// left out and the closing tags.
const TAIL: usize = 256;

/// Markup written into a fixed capacity, refusing past its limit.
struct Html {
    text: BudgetString,
    limit: usize,
    /// The limit for its end.
    most: usize,
}

/// The markup is full: what was being written is cut back.
struct Full;

impl Html {
    fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Self::within(budget, MAX_OWN_MARKUP)
    }

    /// Markup that takes its room as it is written, `limit` bytes at most.
    fn growing(budget: &Budget, limit: usize) -> Result<Self, BudgetError> {
        Ok(Self {
            text: BudgetString::new(budget)?,
            limit: limit.saturating_sub(TAIL),
            most: limit,
        })
    }

    /// Markup of at most `capacity` bytes, `TAIL` of them kept for its end.
    fn within(budget: &Budget, capacity: usize) -> Result<Self, BudgetError> {
        Ok(Self {
            text: td_alloc::BudgetString::with_capacity(budget, capacity)?,
            limit: capacity.saturating_sub(TAIL),
            most: capacity,
        })
    }

    fn raw(&mut self, text: &str) -> Result<(), Full> {
        if self.text.len().saturating_add(text.len()) > self.limit {
            return Err(Full);
        }
        self.text.try_push_str(text).map_err(|_| Full)
    }

    /// `text`, escaped for an element's content or a quoted attribute.
    fn escaped(&mut self, text: &str) -> Result<(), Full> {
        let mut rest = text;
        while let Some(at) = rest.find(['&', '<', '>', '"']) {
            let (plain, special) = rest.split_at(at);
            self.raw(plain)?;
            let mut chars = special.chars();
            self.raw(match chars.next() {
                Some('&') => "&amp;",
                Some('<') => "&lt;",
                Some('>') => "&gt;",
                _ => "&quot;",
            })?;
            rest = chars.as_str();
        }
        self.raw(rest)
    }

    /// A number, written without allocating.
    fn number(&mut self, value: impl fmt::Display) -> Result<(), Full> {
        let mut digits = [0u8; 24];
        let text = td_alloc::format_into(&mut digits, format_args!("{value}")).map_err(|_| Full)?;
        self.raw(text)
    }

    /// Writes `entry`, or nothing of it when it does not fit.
    fn entry(&mut self, entry: impl FnOnce(&mut Self) -> Result<(), Full>) -> Result<(), Full> {
        let start = self.text.len();
        entry(self).inspect_err(|_| self.text.truncate(start))
    }

    /// What follows the entries, within the room kept for it: whether it is
    /// written, which only markup that grows (`growing`) can lack memory for.
    fn tail(&mut self, text: &str) -> bool {
        self.limit = self.most;
        self.raw(text).is_ok()
    }
}

/// The history page: the pages visited, the most recent first, each a
/// link to its URL named by its title, else its URL, with its visits;
/// those past the page's bound are counted, not listed.
pub fn history(profile: &Profile, budget: &Budget) -> Result<BudgetString, BudgetError> {
    let mut html = Html::new(budget)?;
    profile.scan(&profile::HISTORY, |found| {
        let mut rows: BudgetVec<(u64, &[u8], &[u8])> =
            td_alloc::BudgetVec::with_capacity(budget, profile::HISTORY.rows)?;
        let _ = html.raw(
            "<!doctype html><title>History</title><h1>History</h1>\
             <p>The pages td-web visited, the latest first. Ctrl+Alt+H searches them. \
             Ctrl+Shift+Backspace forgets them all.</p><ol>",
        );
        let mut beyond = 0usize;
        for (key, value) in found {
            let Some(last) = crate::history::last_visit(value) else {
                continue;
            };
            if rows.push_within_capacity((last, key, value)).is_err() {
                beyond = beyond.saturating_add(1);
            }
        }
        rows.sort_unstable_by_key(|row| core::cmp::Reverse(row.0));
        let mut shown = 0usize;
        for &(_, key, value) in rows.iter() {
            let (Ok(url), Some((visits, title))) = (
                core::str::from_utf8(key),
                crate::history::visits_and_title(value),
            ) else {
                continue;
            };
            let written = html.entry(|html| {
                html.raw("<li><a href=\"")?;
                html.escaped(url)?;
                html.raw("\">")?;
                html.escaped(if title.is_empty() { url } else { title })?;
                html.raw("</a> · ")?;
                html.number(visits)?;
                html.raw(if visits == 1 { " visit" } else { " visits" })?;
                html.raw("</li>")
            });
            if written.is_ok() {
                shown = shown.saturating_add(1);
            }
        }
        html.tail("</ol>");
        let left = rows.len().saturating_sub(shown).saturating_add(beyond);
        if left > 0 {
            html.tail("<p>");
            let _ = html.number(left);
            html.tail(" more not shown here: Ctrl+Alt+H finds them.</p>");
        } else if shown == 0 {
            html.tail("<p>No pages are kept.</p>");
        }
        Ok::<(), BudgetError>(())
    })?;
    Ok(html.text)
}

/// The folder whose list is open as bookmarks are written, its name on
/// the stack: kept without allocating, so no refusal can leave a list
/// unclosed. A name is at most 255 bytes, its length being a byte.
struct Open {
    name: [u8; 255],
    len: usize,
    open: bool,
}

impl Default for Open {
    fn default() -> Self {
        Self {
            name: [0; 255],
            len: 0,
            open: false,
        }
    }
}

impl Open {
    /// Whether `folder`'s list is the one open.
    fn is(&self, folder: &str) -> bool {
        self.open && self.name.get(..self.len) == Some(folder.as_bytes())
    }

    /// Whether a named folder's list is open, not the top's.
    fn named(&self) -> bool {
        self.open && self.len > 0
    }

    /// Opens `folder`'s list.
    fn set(&mut self, folder: &str) {
        let bytes = folder.as_bytes();
        let len = bytes.len().min(self.name.len());
        if let (Some(to), Some(from)) = (self.name.get_mut(..len), bytes.get(..len)) {
            to.copy_from_slice(from);
        }
        self.len = len;
        self.open = true;
    }
}

/// The bookmarks page: by folder, none first, each folder a heading and
/// a list of links named by their titles, else their URLs; those past
/// the page's bound are counted, not listed.
pub fn bookmarks(profile: &Profile, budget: &Budget) -> Result<BudgetString, BudgetError> {
    let mut html = Html::new(budget)?;
    let _ = html.raw(
        "<!doctype html><title>Bookmarks</title><h1>Bookmarks</h1>\
         <p>Ctrl+Alt+B opens the bookmark manager. Ctrl+D keeps the page shown, \
         or lets it go. Ctrl+Shift+D files it \
         in a folder. Ctrl+Shift+I imports a bookmarks file, Ctrl+Shift+X \
         exports one into Downloads.</p>",
    );
    let mut folder = Open::default();
    let (mut shown, mut left) = (0usize, 0usize);
    bookmarks::each_by_folder(profile, budget, |bookmark| {
        let new_folder = !folder.is(bookmark.folder);
        let written = html.entry(|html| {
            if new_folder {
                if folder.open {
                    html.raw("</ul>")?;
                }
                html.raw("<h2>")?;
                html.escaped(if bookmark.folder.is_empty() {
                    "No folder"
                } else {
                    bookmark.folder
                })?;
                html.raw("</h2><ul>")?;
            }
            html.raw("<li><a href=\"")?;
            html.escaped(bookmark.url)?;
            html.raw("\">")?;
            html.escaped(if bookmark.title.is_empty() {
                bookmark.url
            } else {
                bookmark.title
            })?;
            html.raw("</a></li>")
        });
        match written {
            Ok(()) => {
                shown = shown.saturating_add(1);
                if new_folder {
                    folder.set(bookmark.folder);
                }
            }
            Err(Full) => {
                left = left.saturating_add(1);
            }
        }
    })?;
    if folder.open {
        html.tail("</ul>");
    }
    if left > 0 {
        html.tail("<p>");
        let _ = html.number(left);
        html.tail(" more not shown here: Ctrl+Alt+B finds them all.</p>");
    } else if shown == 0 {
        html.tail("<p>No bookmarks are kept.</p>");
    }
    Ok(html.text)
}

/// The most bytes of a bookmarks file td-web exports, made as it grows: every
/// bookmark the table can hold, each character escaped as long as `&quot;`,
/// and their markup.
pub const MAX_EXPORT: usize = 6 * profile::OWN_BOOKMARKS.bytes + 128 * profile::OWN_BOOKMARKS.rows;

/// The bookmarks as a Netscape bookmarks file, as browsers import it:
/// those in no folder at the top, each folder an `<H3>` and its list.
/// None when it does not fit `MAX_EXPORT`, which the table's bound
/// keeps it within.
pub fn netscape(profile: &Profile, budget: &Budget) -> Result<Option<BudgetString>, BudgetError> {
    let mut html = Html::growing(budget, MAX_EXPORT)?;
    let mut fits = html
        .raw(
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
             <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
             <TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
        )
        .is_ok();
    let mut folder = Open::default();
    bookmarks::each_by_folder(profile, budget, |bookmark| {
        let new_folder = !folder.is(bookmark.folder);
        let written = html.entry(|html| {
            if new_folder && !bookmark.folder.is_empty() {
                if folder.named() {
                    html.raw("    </DL><p>\n")?;
                }
                html.raw("    <DT><H3>")?;
                html.escaped(bookmark.folder)?;
                html.raw("</H3>\n    <DL><p>\n")?;
            }
            let indent = if bookmark.folder.is_empty() {
                "    "
            } else {
                "        "
            };
            html.raw(indent)?;
            html.raw("<DT><A HREF=\"")?;
            html.escaped(bookmark.url)?;
            html.raw("\">")?;
            html.escaped(bookmark.title)?;
            html.raw("</A>\n")
        });
        if written.is_err() {
            fits = false;
        } else if new_folder {
            folder.set(bookmark.folder);
        }
    })?;
    if folder.named() {
        fits &= html.tail("    </DL><p>\n");
    }
    fits &= html.tail("</DL><p>\n");
    Ok(fits.then_some(html.text))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use td_fs::TempDir;
    use td_url::Url;

    fn profile_in(dir: &TempDir) -> Profile {
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        profile::open_at(&file, &aside).unwrap().profile
    }

    /// The latest first, titles and URLs escaped, a page without a title
    /// named by its URL.
    #[test]
    fn the_history_page_lists_the_latest_first_escaped() {
        let dir = TempDir::new("td-web-pages").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(4 << 20).unwrap();
        let empty = history(&profile, &budget).unwrap();
        assert!(empty.as_str().contains("<p>No pages are kept.</p>"));
        let at = |text: &str| Url::parse(text).unwrap();
        crate::history::record(
            &profile,
            &budget,
            &at("https://example.org/a?x=1&y=\"2\""),
            Some("<A>"),
            10,
        );
        crate::history::record(&profile, &budget, &at("https://example.org/b"), None, 30);
        crate::history::record(
            &profile,
            &budget,
            &at("https://example.org/c"),
            Some("C & D"),
            20,
        );
        crate::history::record(
            &profile,
            &budget,
            &at("https://example.org/c"),
            Some("C & D"),
            20,
        );
        let page = history(&profile, &budget).unwrap();
        let page = page.as_str();
        let b = page
            .find("<li><a href=\"https://example.org/b\">https://example.org/b</a> · 1 visit</li>");
        let c = page.find("<li><a href=\"https://example.org/c\">C &amp; D</a> · 2 visits</li>");
        let a = page.find(
            "<li><a href=\"https://example.org/a?x=1&amp;y=&quot;2&quot;\">&lt;A&gt;</a> · 1 visit</li>",
        );
        assert!(b.unwrap() < c.unwrap() && c.unwrap() < a.unwrap(), "{page}");
        assert!(page.ends_with("</ol>"));
    }

    #[test]
    fn profile_long_addresses_leave_room_for_smaller_history_links() {
        let dir = TempDir::new("td-web-long-history-links").unwrap();
        let profile = profile_in(&dir);
        let mut write = profile.writing();
        let mut value = [0; 12];
        for (n, key) in [
            "https://example.org/short".to_string(),
            format!("https://example.org/first/{}", "&".repeat(61_000)),
            format!("https://example.org/second/{}", "&".repeat(61_000)),
        ]
        .iter()
        .enumerate()
        {
            value[7] = n as u8;
            write.put(&crate::profile::HISTORY, key.as_bytes(), &value);
        }
        write.commit().unwrap();
        let page = history(&profile, &Budget::new(4 << 20).unwrap()).unwrap();
        assert!(page.contains("example.org/second/"));
        assert!(page.contains("example.org/short"));
        assert!(page.contains("1 more not shown"));
    }

    /// Past the page's bound the oldest are counted, not listed, and the
    /// markup stays within it.
    #[test]
    fn the_history_page_counts_what_it_cannot_list() {
        let dir = TempDir::new("td-web-pages").unwrap();
        let profile = profile_in(&dir);
        // Each escaped five times over, twice: as the link and its name.
        let ampersands = "&".repeat(1500);
        let budget = Budget::new(4 << 20).unwrap();
        let mut kept = 0;
        for page in 0..300u64 {
            let at = Url::parse(&format!("https://example.org/{page}/{ampersands}")).unwrap();
            crate::history::record(&profile, &budget, &at, None, page);
        }
        profile.each(&profile::HISTORY, |_, _| kept += 1);
        let page = history(&profile, &Budget::new(4 << 20).unwrap()).unwrap();
        let page = page.as_str();
        assert!(page.len() <= MAX_OWN_MARKUP);
        let listed = page.matches("<li>").count();
        assert!(listed > 0 && listed < kept, "{listed} of {kept}");
        assert!(page.contains(&format!(
            "<p>{} more not shown here: Ctrl+Alt+H finds them.</p>",
            kept - listed
        )));
        assert!(page.contains("example.org/299/"), "the latest listed");
        assert!(page.ends_with(" more not shown here: Ctrl+Alt+H finds them.</p>"));
    }

    #[test]
    fn long_bookmark_left_out_of_the_page_leaves_room_for_shorter_links() {
        let dir = TempDir::new("td-web-pages").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(8 << 20).unwrap();
        let count = MAX_OWN_MARKUP / crate::address::MAX_URL;
        bookmarks::add_all(&profile, &budget, |put| {
            for n in 0..count {
                let start = format!("https://example.org/{n}/");
                let tail = "x".repeat(crate::address::MAX_URL - start.len());
                put("", "Long", &format!("{start}{tail}"));
            }
            put("After", "Short", "https://short.example/");
        })
        .unwrap();
        let page = bookmarks(&profile, &budget).unwrap();
        let page = page.as_str();
        assert!(page.len() <= MAX_OWN_MARKUP);
        assert_eq!(page.matches("<li>").count(), count);
        assert!(page.contains("1 more not shown"));
        assert!(page.contains(
            "<h2>After</h2><ul><li><a href=\"https://short.example/\">Short</a></li></ul>"
        ));
    }

    /// The exported file reads back as the bookmarks it was written from,
    /// folders and escapes included.
    #[test]
    fn the_netscape_export_reads_back() {
        let dir = TempDir::new("td-web-pages").unwrap();
        let profile = profile_in(&dir);
        let budget = Budget::new(8 << 20).unwrap();
        bookmarks::add_all(&profile, &budget, |put| {
            put("", "Plain", "https://plain.example/");
            put("A & B", "<Q>", "https://q.example/?a=1&lt;b=\"2\"");
            put("A & B", "Second", "https://second.example/");
            put("Z", "", "https://z.example/");
        })
        .unwrap();
        let file = netscape(&profile, &budget).unwrap().unwrap();
        let mut read = Vec::new();
        bookmarks::read_netscape(file.as_str(), &budget, |folder, title, url| {
            read.push(format!("{folder}|{title}|{url}"))
        })
        .unwrap();
        assert_eq!(
            read,
            [
                "|Plain|https://plain.example/",
                "A & B|<Q>|https://q.example/?a=1&lt;b=%222%22",
                "A & B|Second|https://second.example/",
                "Z||https://z.example/",
            ]
        );
        let page = bookmarks(&profile, &budget).unwrap();
        let page = page.as_str();
        assert!(page.contains(
            "<h2>No folder</h2><ul><li><a href=\"https://plain.example/\">Plain</a></li></ul>"
        ));
        assert!(page.contains("<h2>A &amp; B</h2>"));
        assert!(page.contains("<a href=\"https://z.example/\">https://z.example/</a>"));
    }
}
