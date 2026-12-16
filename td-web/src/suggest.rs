//! Address-row suggestions (DESIGN.md §8, "Suggestions"): the pages of
//! the history whose URL or title holds what is typed. Rank address
//! prefixes first, then visits and recency.

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};

use crate::history;
use crate::profile::{self, Profile};

/// The most suggestions offered at once.
pub const MAX_SUGGESTIONS: usize = 5;
/// The fewest bytes typed before any is offered.
pub const MIN_TYPED: usize = 2;

/// A page suggested: its URL, and its title, maybe empty.
pub struct Suggestion {
    pub url: BudgetString,
    pub title: BudgetString,
}

/// Whether `hay` holds `needle`, ASCII letters in either case alike.
fn holds(hay: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && hay
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// A history row taken: its rank, its URL and its title.
type Ranked<'a> = ((bool, u32, u64), &'a str, &'a str);

fn prefix(url: &str, typed: &str) -> bool {
    let starts = |text: &str| {
        text.get(..typed.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(typed))
    };
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    starts(url) || starts(rest) || rest.strip_prefix("www.").is_some_and(starts)
}

/// The suggestions for `typed`, its spaces about it trimmed, copied into
/// `budget`: none for fewer than `MIN_TYPED` bytes.
pub fn suggest(
    profile: &Profile,
    typed: &str,
    budget: &Budget,
) -> Result<BudgetVec<Suggestion>, BudgetError> {
    let mut out = td_alloc::BudgetVec::with_capacity(budget, MAX_SUGGESTIONS)?;
    let typed = typed.trim();
    if typed.len() < MIN_TYPED {
        return Ok(out);
    }
    profile.scan(&profile::HISTORY, |rows| {
        let mut best: [Option<Ranked<'_>>; MAX_SUGGESTIONS] = [None; MAX_SUGGESTIONS];
        for (key, value) in rows {
            let (Ok(url), Some((visits, title)), Some(last)) = (
                core::str::from_utf8(key),
                history::visits_and_title(value),
                history::last_visit(value),
            ) else {
                continue;
            };
            if !holds(url, typed) && !holds(title, typed) {
                continue;
            }
            // Into its place among the best, the least of them let go.
            let mut moving = Some(((prefix(url, typed), visits, last), url, title));
            for slot in best.iter_mut() {
                match (moving, *slot) {
                    (Some(this), None) => {
                        *slot = Some(this);
                        moving = None;
                    }
                    (Some(this), Some(there)) if this.0 > there.0 => {
                        *slot = Some(this);
                        moving = Some(there);
                    }
                    _ => {}
                }
            }
        }
        for (_, url, title) in best.iter().flatten() {
            let suggestion = Suggestion {
                url: BudgetString::copy(budget, url)?,
                title: BudgetString::copy(budget, title)?,
            };
            if out.push_within_capacity(suggestion).is_err() {
                break;
            }
        }
        Ok::<(), BudgetError>(())
    })?;
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use td_fs::TempDir;
    use td_url::Url;

    fn urls(found: &BudgetVec<Suggestion>) -> Vec<&str> {
        found.iter().map(|s| s.url.as_str()).collect()
    }

    /// The URL or the title holds what is typed, case aside; the most
    /// visited first, then the most recent; at most `MAX_SUGGESTIONS`.
    #[test]
    fn suggestions_rank_the_history_by_visits_then_time() {
        let dir = TempDir::new("td-web-suggest").unwrap();
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        let profile = profile::open_at(&file, &aside).unwrap().profile;
        let at = |text: &str| Url::parse(text).unwrap();
        let budget = Budget::new(1 << 20).unwrap();
        history::record(&profile, &at("https://example.org/a"), Some("Alpha"), 10);
        history::record(&profile, &at("https://example.org/b"), Some("Beta"), 30);
        history::record(
            &profile,
            &at("https://other.example/"),
            Some("EXAMPLE news"),
            20,
        );
        history::record(&profile, &at("https://example.org/a"), Some("Alpha"), 5);
        history::record(&profile, &at("https://unrelated.test/"), None, 40);
        for stamp in 41..45 {
            history::record(
                &profile,
                &at("https://other.example/"),
                Some("EXAMPLE news"),
                stamp,
            );
        }
        let found = suggest(&profile, " Example ", &budget).unwrap();
        assert_eq!(
            urls(&found),
            [
                "https://example.org/a",
                "https://example.org/b",
                "https://other.example/"
            ]
        );
        assert_eq!(found.first().unwrap().title.as_str(), "Alpha");
        assert!(suggest(&profile, "e", &budget).unwrap().is_empty());
        assert_eq!(
            urls(&suggest(&profile, "news", &budget).unwrap()),
            ["https://other.example/"]
        );
        for page in 0..10 {
            history::record(
                &profile,
                &at(&format!("https://many.test/{page}")),
                None,
                page,
            );
        }
        let many = suggest(&profile, "many", &budget).unwrap();
        assert_eq!(many.len(), MAX_SUGGESTIONS);
        assert_eq!(many.first().unwrap().url.as_str(), "https://many.test/9");
    }
}
