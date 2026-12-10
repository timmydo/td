//! Pages of td-web's own (DESIGN.md §6, "Pages of td-web's own"): lists
//! td-web writes as markup from its profile, the history's here, each
//! within `td_page::tree::MAX_OWN_MARKUP`, its text escaped, its links
//! absolute URLs the profile kept.

use core::fmt;

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};
use td_page::tree::MAX_OWN_MARKUP;

use crate::profile::{self, Profile};

/// The room kept for what follows the last entry: the count of those
/// left out and the closing tags.
const TAIL: usize = 256;

/// Markup written into a fixed capacity, refusing past its limit.
struct Html {
    text: BudgetString,
    limit: usize,
}

/// The markup is full: what was being written is cut back.
struct Full;

impl Html {
    fn new(budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            text: td_alloc::BudgetString::with_capacity(budget, MAX_OWN_MARKUP)?,
            limit: MAX_OWN_MARKUP.saturating_sub(TAIL),
        })
    }

    fn raw(&mut self, text: &str) -> Result<(), Full> {
        if self.text.len().saturating_add(text.len()) > self.limit {
            return Err(Full);
        }
        self.text.push_str_within_capacity(text).map_err(|_| Full)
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

    /// What follows the entries, within the room kept for it.
    fn tail(&mut self, text: &str) {
        self.limit = MAX_OWN_MARKUP;
        let _ = self.raw(text);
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
             <p>The pages td-web visited, the latest first. \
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
            if written.is_err() {
                break;
            }
            shown = shown.saturating_add(1);
        }
        html.tail("</ol>");
        let left = rows.len().saturating_sub(shown).saturating_add(beyond);
        if left > 0 {
            html.tail("<p>");
            let _ = html.number(left);
            html.tail(" more not shown.</p>");
        } else if shown == 0 {
            html.tail("<p>No pages are kept.</p>");
        }
        Ok::<(), BudgetError>(())
    })?;
    Ok(html.text)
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
            &at("https://example.org/a?x=1&y=\"2\""),
            Some("<A>"),
            10,
        );
        crate::history::record(&profile, &at("https://example.org/b"), None, 30);
        crate::history::record(&profile, &at("https://example.org/c"), Some("C & D"), 20);
        crate::history::record(&profile, &at("https://example.org/c"), Some("C & D"), 20);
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

    /// Past the page's bound the oldest are counted, not listed, and the
    /// markup stays within it.
    #[test]
    fn the_history_page_counts_what_it_cannot_list() {
        let dir = TempDir::new("td-web-pages").unwrap();
        let profile = profile_in(&dir);
        // Each escaped five times over, twice: as the link and its name.
        let ampersands = "&".repeat(1500);
        let mut kept = 0;
        for page in 0..300u64 {
            let at = Url::parse(&format!("https://example.org/{page}/{ampersands}")).unwrap();
            crate::history::record(&profile, &at, None, page);
        }
        profile.each(&profile::HISTORY, |_, _| kept += 1);
        let page = history(&profile, &Budget::new(4 << 20).unwrap()).unwrap();
        let page = page.as_str();
        assert!(page.len() <= MAX_OWN_MARKUP);
        let listed = page.matches("<li>").count();
        assert!(listed > 0 && listed < kept, "{listed} of {kept}");
        assert!(page.contains(&format!("<p>{} more not shown.</p>", kept - listed)));
        assert!(page.contains("example.org/299/"), "the latest listed");
        assert!(page.ends_with(" more not shown.</p>"));
    }
}
