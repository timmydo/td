//! The history (DESIGN.md §6, "History"): each page visited, by its URL,
//! with its title, its last visit and how many visits, kept in the
//! profile's `history` table. Long addresses reclaim bytes only from
//! older long ones. A private window keeps none.

use td_url::Url;

use crate::profile::{self, Forgetting, Profile};

/// The most bytes of a title kept; a longer one is cut at a character.
pub const MAX_TITLE: usize = 256;
/// What precedes a row's title: its last visit, eight bytes, and its
/// visits, four.
const HEAD: usize = 12;

/// `title`'s longest prefix within `MAX_TITLE` bytes that ends at a
/// character.
fn cut(title: &str) -> &str {
    let mut end = title.len().min(MAX_TITLE);
    while !title.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    title.get(..end).unwrap_or_default()
}

/// The visits a row's value counts: its four bytes after the last visit.
fn visits_of(value: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(value.get(8..HEAD)?.try_into().ok()?))
}

/// The last visit a row's value holds, in seconds since the epoch.
pub fn last_visit(value: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(value.get(..8)?.try_into().ok()?))
}

/// A row's visits and its title; none when td-web did not write it.
pub fn visits_and_title(value: &[u8]) -> Option<(u32, &str)> {
    Some((
        visits_of(value)?,
        core::str::from_utf8(value.get(HEAD..)?).ok()?,
    ))
}

/// The last visit, by which the oldest is let go.
fn last_of(value: &[u8]) -> u64 {
    last_visit(value).unwrap_or(0)
}

/// Records a visit to `url`, titled `title`, at `now`: its visits one
/// more, its last visit `now`. Whether the whole record was kept.
pub fn record(
    profile: &Profile,
    budget: &td_alloc::Budget,
    url: &Url,
    title: Option<&str>,
    now: u64,
) -> bool {
    let Ok(key) = crate::blocking::page_text(url, budget) else {
        return false;
    };
    let key = key.as_bytes();
    let title = cut(title.unwrap_or_default());
    let mut writing = profile.writing();
    let visits = writing
        .get(&profile::HISTORY, key)
        .and_then(visits_of)
        .unwrap_or(0)
        .saturating_add(1);
    let mut value = [0u8; HEAD + MAX_TITLE];
    let Some(head) = value.get_mut(..HEAD) else {
        return false;
    };
    let (last, count) = head.split_at_mut(8);
    last.copy_from_slice(&now.to_be_bytes());
    count.copy_from_slice(&visits.to_be_bytes());
    let end = HEAD.saturating_add(title.len());
    let Some(text) = value.get_mut(HEAD..end) else {
        return false;
    };
    text.copy_from_slice(title.as_bytes());
    let Some(value) = value.get(..end) else {
        return false;
    };
    let table = &profile::HISTORY;
    writing.put(table, key, value);
    let fits = if key.len() > td_url::MAX_URL {
        let (rows, bytes) = writing.usage(table);
        if bytes > table.bytes {
            writing.fit_where(table, |old| old.len() > td_url::MAX_URL, last_of)
        } else {
            // A full row count alone may cost one visit of any size.
            rows <= table.rows || (rows == table.rows + 1 && writing.fit(table, last_of))
        }
    } else {
        writing.fit(table, last_of)
    };
    fits && writing.commit().is_ok()
}

/// Forgets the whole history, its log rewritten so its URLs and titles
/// leave the file: how many pages it held, and what the profile did.
pub fn forget(profile: &Profile) -> (usize, Forgetting) {
    let mut writing = profile.writing();
    let rows = writing.rows(&profile::HISTORY);
    writing.clear(&profile::HISTORY);
    writing.clear(&profile::SESSION);
    (rows, writing.commit_and_rewrite())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_fs::TempDir;

    struct Visit<'a> {
        url: &'a str,
        title: &'a str,
        last: u64,
        visits: u32,
    }

    fn each(profile: &Profile, mut visit: impl FnMut(Visit<'_>)) {
        profile.each(&profile::HISTORY, |key, value| {
            visit(Visit {
                url: core::str::from_utf8(key).unwrap(),
                title: core::str::from_utf8(&value[HEAD..]).unwrap(),
                last: last_of(value),
                visits: visits_of(value).unwrap(),
            })
        });
    }

    fn profile_in(dir: &TempDir) -> Profile {
        let file = dir.path().join("td-web/profile.tdkv");
        let aside = dir.path().join("td-web/profile.tdkv.damaged");
        profile::open_at(&file, &aside).unwrap().profile
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn all(profile: &Profile) -> Vec<(String, String, u64, u32)> {
        let mut found = Vec::new();
        each(profile, |visit| {
            found.push((
                visit.url.to_string(),
                visit.title.to_string(),
                visit.last,
                visit.visits,
            ))
        });
        found
    }

    #[test]
    fn profile_long_addresses_rotate_when_the_row_count_is_full() {
        let dir = TempDir::new("td-web-history-rows").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let mut write = profile.writing();
        for n in 0..profile::HISTORY.rows {
            let page = format!("https://example.org/{n}");
            let mut value = [0; HEAD];
            value[..8].copy_from_slice(&((profile::HISTORY.rows - n) as u64).to_be_bytes());
            write.put(&profile::HISTORY, page.as_bytes(), &value);
        }
        write.commit().unwrap();
        let long = format!("https://example.org/{}", "x".repeat(6000));
        let at = crate::address::parse(&budget, &long).unwrap();
        assert!(record(&profile, &budget, &at, None, 2000));
        let kept = all(&profile);
        assert_eq!(kept.len(), profile::HISTORY.rows);
        assert!(kept.iter().any(|(url, ..)| *url == long));
        let oldest = format!("https://example.org/{}", profile::HISTORY.rows - 1);
        assert!(kept.iter().all(|(url, ..)| *url != oldest));
    }

    #[test]
    fn profile_long_addresses_rotate_only_long_visits_for_bytes() {
        let dir = TempDir::new("td-web-history-bytes").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let short = "https://example.org/start";
        assert!(record(&profile, &budget, &url(short), None, 1));
        for n in 0..8 {
            let prefix = format!("https://example.org/{n}/");
            let page = format!(
                "{prefix}{}",
                "x".repeat(crate::address::MAX_URL - prefix.len())
            );
            let at = crate::address::parse(&budget, &page).unwrap();
            assert!(record(&profile, &budget, &at, None, 2 + n));
        }
        let history = all(&profile);
        assert_eq!(history.len(), 8);
        assert!(history.iter().any(|(key, ..)| key == short));
        assert!(history
            .iter()
            .any(|(key, ..)| key.starts_with("https://example.org/7/")));
        assert!(history
            .iter()
            .all(|(key, ..)| !key.starts_with("https://example.org/0/")));
    }

    /// A visit is kept by its URL with its title and time, a second
    /// counted and its title and time the latest; the whole history is
    /// forgotten at once, and it outlives the run.
    #[test]
    fn visits_are_counted_kept_and_forgotten() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        record(
            &profile,
            &budget,
            &url("https://example.org/a?q=1"),
            Some("A"),
            10,
        );
        record(&profile, &budget, &url("https://example.org/b"), None, 20);
        record(
            &profile,
            &budget,
            &url("https://example.org/a?q=1"),
            Some("A again"),
            30,
        );
        drop(profile);
        let profile = profile_in(&dir);
        assert_eq!(
            all(&profile),
            [
                ("https://example.org/a?q=1".into(), "A again".into(), 30, 2),
                ("https://example.org/b".into(), String::new(), 20, 1),
            ]
        );
        assert_eq!(forget(&profile), (2, Forgetting::Done));
        assert!(all(&profile).is_empty());
        // Out of the file, not just out of the live rows.
        let file = std::fs::read(dir.path().join("td-web/profile.tdkv")).unwrap();
        assert!(!file.windows(11).any(|window| window == b"example.org"));
        assert!(!file.windows(7).any(|window| window == b"A again"));
        assert_eq!(forget(&profile), (0, Forgetting::Done));
    }

    /// A title past `MAX_TITLE` is cut at a character within it.
    #[test]
    fn a_long_title_is_cut_at_a_character() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let title = format!("{}é", "t".repeat(MAX_TITLE - 1));
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        record(
            &profile,
            &budget,
            &url("https://example.org/"),
            Some(&title),
            1,
        );
        let kept = all(&profile);
        assert_eq!(kept[0].1, "t".repeat(MAX_TITLE - 1));
    }

    /// Past its share the history lets its least recently visited go.
    #[test]
    fn the_least_recently_visited_go_first() {
        let dir = TempDir::new("td-web-history").unwrap();
        let profile = profile_in(&dir);
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        for page in 0..profile::HISTORY.rows + 5 {
            let at = url(&format!("https://example.org/{page}"));
            record(&profile, &budget, &at, None, 100 + page as u64);
        }
        // The first page visited again is recent once more.
        record(
            &profile,
            &budget,
            &url("https://example.org/0"),
            None,
            10_000,
        );
        let kept = all(&profile);
        assert_eq!(kept.len(), profile::HISTORY.rows);
        let has = |page: &str| kept.iter().any(|visit| visit.0.ends_with(page));
        assert!(has("/0"));
        assert!(!has("/1") && !has("/5"));
        assert!(has("/6") && has(&format!("/{}", profile::HISTORY.rows + 4)));
    }
}
