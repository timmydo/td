//! Address-row suggestions from one snapshot of bookmarks and history.

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};

use crate::history;
#[cfg(test)]
use crate::profile;
use crate::profile::Profile;

/// The most suggestions offered at once.
pub const MAX_SUGGESTIONS: usize = 5;
/// The fewest bytes typed before any is offered.
pub const MIN_TYPED: usize = 2;

/// A page suggested: its URL, and its title, maybe empty.
#[derive(PartialEq)]
pub struct Suggestion {
    rank: (bool, bool, u32, u64),
    pub url: BudgetString,
    pub title: BudgetString,
}

/// Whether `hay` holds `needle`, ASCII letters in either case alike.
pub(crate) fn holds(hay: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && hay
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// A history row taken: its rank, its URL and its title.
type Ranked<'a> = ((bool, bool, u32, u64), &'a str, &'a str);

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

/// Read one slice, folding it into the five best matches so far.
pub fn next(
    profile: &Profile,
    typed: &str,
    budget: &Budget,
    offset: usize,
    previous: &[Suggestion],
) -> Result<(BudgetVec<Suggestion>, Option<usize>), BudgetError> {
    let mut out = td_alloc::BudgetVec::with_capacity(budget, MAX_SUGGESTIONS)?;
    let typed = typed.trim();
    if typed.len() < MIN_TYPED {
        return Ok((out, None));
    }
    let more = history::batch(profile, offset, |rows, total| {
        profile.places(|bookmarks, history| {
            let mut best: [Option<Ranked<'_>>; MAX_SUGGESTIONS] = [None; MAX_SUGGESTIONS];
            let kept = bookmarks
                .iter()
                .filter(|_| offset == 0)
                .flat_map(|table| table.iter())
                .filter_map(|(key, value)| {
                    let mark = crate::bookmarks::read(key, value)?;
                    let visits = history.as_ref().and_then(|t| t.get(mark.url.as_bytes()));
                    let (count, last_title) = visits
                        .and_then(history::visits_and_title)
                        .unwrap_or((0, ""));
                    let title = if !holds(mark.title, typed) && holds(last_title, typed) {
                        last_title
                    } else {
                        mark.title
                    };
                    Some((
                        mark.url,
                        title,
                        true,
                        count,
                        visits.and_then(history::last_visit).unwrap_or(0),
                    ))
                });
            let past = rows.iter().rev().filter_map(|row| {
                let (url, value) = row.read()?;
                let (visits, title) = history::visits_and_title(value)?;
                Some((url, title, false, visits, history::last_visit(value)?))
            });
            for (slot, old) in best.iter_mut().zip(previous) {
                *slot = Some((old.rank, old.url.as_str(), old.title.as_str()));
            }
            for (url, title, saved, visits, last) in kept.chain(past) {
                if !holds(url, typed) && !holds(title, typed)
                    || best.iter().flatten().any(|row| row.1 == url)
                {
                    continue;
                }
                let mut moving = Some(((prefix(url, typed), saved, visits, last), url, title));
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
            for (rank, url, title) in best.iter().flatten() {
                let suggestion = Suggestion {
                    rank: *rank,
                    url: BudgetString::copy(budget, url)?,
                    title: BudgetString::copy(budget, title)?,
                };
                if out.push_within_capacity(suggestion).is_err() {
                    break;
                }
            }
            let end = offset.saturating_add(rows.len());
            Ok::<_, BudgetError>((end < total).then_some(end))
        })
    })?;
    Ok((out, more))
}

#[cfg(test)]
pub fn suggest(
    profile: &Profile,
    typed: &str,
    budget: &Budget,
) -> Result<BudgetVec<Suggestion>, BudgetError> {
    let (mut best, mut more) = next(profile, typed, budget, 0, &[])?;
    while let Some(offset) = more {
        (best, more) = next(profile, typed, budget, offset, &best)?;
    }
    Ok(best)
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
        history::record(
            &profile,
            &budget,
            &at("https://example.org/a"),
            Some("Alpha"),
            10,
        );
        history::record(
            &profile,
            &budget,
            &at("https://example.org/b"),
            Some("Beta"),
            30,
        );
        history::record(
            &profile,
            &budget,
            &at("https://other.example/"),
            Some("EXAMPLE news"),
            20,
        );
        history::record(
            &profile,
            &budget,
            &at("https://example.org/a"),
            Some("Alpha"),
            5,
        );
        history::record(&profile, &budget, &at("https://unrelated.test/"), None, 40);
        for stamp in 41..45 {
            history::record(
                &profile,
                &budget,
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
                &budget,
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
